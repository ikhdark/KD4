use crate::config_layer::config_layer_metadata_to_api;
use crate::config_layer::config_layer_to_api;
use crate::config_manager::ConfigManager;
use codex_app_server_protocol_types::Config as ApiConfig;
use codex_app_server_protocol_types::ConfigBatchWriteParams;
use codex_app_server_protocol_types::ConfigReadParams;
use codex_app_server_protocol_types::ConfigReadResponse;
use codex_app_server_protocol_types::ConfigValueWriteParams;
use codex_app_server_protocol_types::ConfigWriteErrorCode;
use codex_app_server_protocol_types::ConfigWriteResponse;
use codex_app_server_protocol_types::MergeStrategy;
use codex_app_server_protocol_types::OverriddenMetadata;
use codex_app_server_protocol_types::WriteStatus;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerMetadata;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::ConfigRequirementsToml;
use codex_config::config_toml::ConfigToml;
use codex_config::is_multi_agent_v2_feature_path;
use codex_config::merge_owned_config_values;
use codex_config::normalize_multi_agent_v2_feature_value;
use codex_core::config::deserialize_config_toml_with_base;
use codex_core::config::edit::ConfigEdit;
use codex_core::config::edit::ConfigEditsBuilder;
use codex_core::config::edit::validate_effective_model_provider;
use codex_core::config::resolve_configured_features;
use codex_core::config::validate_feature_requirements_for_config_toml;
use codex_features::Features;
use codex_file_system::SymlinkWritePaths;
use codex_file_system::resolve_symlink_write_paths;
use codex_utils_absolute_path as path_utils;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use thiserror::Error;
use toml::Value as TomlValue;
use toml_edit::Item as TomlItem;

#[derive(Debug, Error)]
pub enum ConfigManagerError {
    #[error("{0}")]
    InvalidProvenance(String),

    #[error("{message}")]
    Write {
        code: ConfigWriteErrorCode,
        message: String,
    },

    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("{context}: {source}")]
    Json {
        context: &'static str,
        #[source]
        source: serde_json::Error,
    },

    #[error("{context}: {source}")]
    Toml {
        context: &'static str,
        #[source]
        source: toml::de::Error,
    },

    #[error("{context}: {source}")]
    Anyhow {
        context: &'static str,
        #[source]
        source: anyhow::Error,
    },
}

impl ConfigManagerError {
    fn write(code: ConfigWriteErrorCode, message: impl Into<String>) -> Self {
        Self::Write {
            code,
            message: message.into(),
        }
    }

    fn io(context: &'static str, source: std::io::Error) -> Self {
        Self::Io { context, source }
    }

    fn json(context: &'static str, source: serde_json::Error) -> Self {
        Self::Json { context, source }
    }

    fn toml(context: &'static str, source: toml::de::Error) -> Self {
        Self::Toml { context, source }
    }

    fn anyhow(context: &'static str, source: anyhow::Error) -> Self {
        Self::Anyhow { context, source }
    }

    pub fn write_error_code(&self) -> Option<ConfigWriteErrorCode> {
        match self {
            Self::Write { code, .. } => Some(code.clone()),
            _ => None,
        }
    }
}

impl ConfigManager {
    pub async fn read(
        &self,
        params: ConfigReadParams,
    ) -> Result<(ConfigReadResponse, Features), ConfigManagerError> {
        let explain = params
            .explain_paths
            .as_deref()
            .map(parse_explain_paths)
            .transpose()
            .map_err(ConfigManagerError::InvalidProvenance)?;
        let cwd = params
            .cwd
            .as_deref()
            .map(|cwd| AbsolutePathBuf::try_from(PathBuf::from(cwd)))
            .transpose()
            .map_err(|err| {
                ConfigManagerError::io("failed to resolve config cwd to an absolute path", err)
            })?;
        let (layers, candidate) = self
            .load_config_layers_with_candidate(cwd)
            .await
            .map_err(|err| ConfigManagerError::io("failed to read configuration layers", err))?;

        let effective_config_toml: ConfigToml = layers
            .effective_config()
            .try_into()
            .inspect_err(|_| candidate.reject_loaded_candidate())
            .map_err(|err| ConfigManagerError::toml("invalid configuration", err))?;

        let mut features = resolve_configured_features(
            &effective_config_toml,
            layers.requirements().feature_requirements.as_ref(),
        )
        .inspect_err(|_| candidate.reject_loaded_candidate())
        .map_err(|err| ConfigManagerError::io("failed to resolve configuration features", err))?;
        self.apply_runtime_feature_enablement_to_features(&mut features, &layers);

        if let Some(explain) = explain {
            let cwd = params.cwd.as_deref().map(Path::new);
            let provenance = explain_config_paths(&layers, &explain, cwd);
            return Ok((
                ConfigReadResponse {
                    config: ApiConfig::default(),
                    origins: Default::default(),
                    layers: None,
                    provenance: Some(provenance),
                },
                features,
            ));
        }

        let json_value = serde_json::to_value(&effective_config_toml)
            .map_err(|err| ConfigManagerError::json("failed to serialize configuration", err))?;
        let config: ApiConfig = serde_json::from_value(json_value)
            .map_err(|err| ConfigManagerError::json("failed to deserialize configuration", err))?;

        let mut response = ConfigReadResponse {
            config,
            provenance: None,
            origins: layers
                .origins()
                .into_iter()
                .map(|(path, metadata)| (path, config_layer_metadata_to_api(metadata)))
                .collect(),
            layers: params.include_layers.then(|| {
                layers
                    .get_layers(
                        ConfigLayerStackOrdering::HighestPrecedenceFirst,
                        /*include_disabled*/ true,
                    )
                    .iter()
                    .map(|layer| config_layer_to_api(layer.as_layer()))
                    .collect()
            }),
        };

        // Exporter credentials stay in runtime config; the public projection of
        // both the effective config and every included layer never returns them.
        if let Some(otel) = response.config.additional.get_mut("otel") {
            redact_otel_exporter_headers(otel);
        }
        for layer in response.layers.iter_mut().flatten() {
            if let Some(otel) = layer.config.get_mut("otel") {
                redact_otel_exporter_headers(otel);
            }
        }

        Ok((response, features))
    }

    pub async fn read_requirements(
        &self,
    ) -> Result<Option<ConfigRequirementsToml>, ConfigManagerError> {
        let layers = self
            .load_thread_agnostic_config()
            .await
            .map_err(|err| ConfigManagerError::io("failed to read configuration layers", err))?;

        let requirements = layers.requirements_toml().clone();
        if requirements.is_empty() {
            Ok(None)
        } else {
            Ok(Some(requirements))
        }
    }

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
        edits: Vec<(String, JsonValue, MergeStrategy)>,
    ) -> Result<ConfigWriteResponse, ConfigManagerError> {
        let allowed_path = self
            .user_config_path()
            .map_err(|err| ConfigManagerError::io("failed to resolve user config path", err))?;
        let provided_path = match file_path {
            Some(path) => AbsolutePathBuf::from_absolute_path(PathBuf::from(path))
                .map_err(|err| ConfigManagerError::io("failed to resolve user config path", err))?,
            None => allowed_path.clone(),
        };

        if !path_utils::paths_match_after_normalization(&allowed_path, &provided_path) {
            return Err(ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigLayerReadonly,
                "Only writes to the user config are allowed",
            ));
        }

        // Capture the exact on-disk representation before loading the migrated
        // config layer. The client version fingerprints the loader's projection,
        // while the atomic writer compares the raw TOML under its file lock.
        // Feature normalization preserves intent against the latest document.
        // Reject an intervening write rather than validate/report an older view.
        let writer_expected_version = Some(codex_config::version_for_toml(
            &read_raw_user_config(&allowed_path).await?,
        ));
        let policy_generation = self.policy_generation();
        let layers = self
            .load_thread_agnostic_config()
            .await
            .map_err(|err| ConfigManagerError::io("failed to load configuration", err))?;
        let user_layer = match layers.get_active_user_layer() {
            Some(layer) => Cow::Borrowed(layer),
            None => Cow::Owned(create_empty_user_layer(&allowed_path).await?),
        };

        if let Some(expected) = expected_version.as_deref()
            && expected != user_layer.version
        {
            return Err(ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigVersionConflict,
                "Configuration was modified since last read. Fetch latest version and retry.",
            ));
        }

        let mut user_config = user_layer.config.clone();
        let mut parsed_segments = Vec::new();
        let mut config_edits = Vec::new();

        for (key_path, value, strategy) in edits.into_iter() {
            let mut segments = parse_key_path(&key_path).map_err(|message| {
                ConfigManagerError::write(ConfigWriteErrorCode::ConfigValidationError, message)
            })?;
            if !value.is_null() {
                match segments.as_slice() {
                    [segment] if segment == "profile" => {
                        return Err(ConfigManagerError::write(
                            ConfigWriteErrorCode::ConfigValidationError,
                            "`profile` is a legacy config selector and can no longer be written; use `--profile <name>` with `<name>.config.toml` instead",
                        ));
                    }
                    [segment, ..] if segment == "profiles" => {
                        return Err(ConfigManagerError::write(
                            ConfigWriteErrorCode::ConfigValidationError,
                            "`profiles` contains legacy config profile tables and can no longer be written; use `--profile <name>` with `<name>.config.toml` instead",
                        ));
                    }
                    _ => {}
                }
            }
            let original_value = value_at_semantic_path(&user_config, &segments).cloned();
            let parsed_value = parse_value(value).map_err(|message| {
                ConfigManagerError::write(ConfigWriteErrorCode::ConfigValidationError, message)
            })?;

            let upsert = matches!(strategy, MergeStrategy::Upsert);
            apply_merge(&mut user_config, &segments, parsed_value.as_ref(), strategy).map_err(
                |err| match err {
                    MergeError::Validation(message) => ConfigManagerError::write(
                        ConfigWriteErrorCode::ConfigValidationError,
                        message,
                    ),
                },
            )?;
            restore_redacted_otel_headers(&mut user_config, &user_layer.config).map_err(
                |message| {
                    ConfigManagerError::write(ConfigWriteErrorCode::ConfigValidationError, message)
                },
            )?;

            let updated_value = value_at_semantic_path(&user_config, &segments).cloned();
            if original_value != updated_value {
                let edit = match updated_value {
                    Some(value) => {
                        // Preserve mixed-form intent for the writer's current document,
                        // rather than persisting settings copied from this earlier view.
                        let value = match (&parsed_value, &original_value) {
                            (Some(parsed @ TomlValue::Boolean(_)), _)
                                if is_multi_agent_v2_feature_path(&segments) => parsed,
                            (Some(parsed @ TomlValue::Table(_)), Some(TomlValue::Boolean(_)))
                                if is_multi_agent_v2_feature_path(&segments) => parsed,
                            _ => &value,
                        };
                        ConfigEdit::SetPath {
                            segments: segments.clone(),
                            value: toml_value_to_item(value).map_err(|err| {
                                ConfigManagerError::anyhow("failed to build config edits", err)
                            })?,
                        }
                    }
                    None => ConfigEdit::ClearPath {
                        segments: segments.clone(),
                    },
                };
                config_edits.push(edit);
            }

            record_edit_paths(
                &mut parsed_segments,
                &mut segments,
                parsed_value.as_ref(),
                upsert,
            );
        }

        // hooks/list returns an opaque declaration/content approval value for plugin
        // hooks. Split it on persistence so declaration-only readers still recognize
        // the declaration approval and the content approval is kept separately.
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
                    config_edits.push(ConfigEdit::SetPath {
                        segments: vec!["hooks".into(), "state".into(), key.clone(), field.into()],
                        value: toml_value_to_item(&value).map_err(|err| {
                            ConfigManagerError::anyhow("failed to build config edits", err)
                        })?,
                    });
                    state.insert(field.to_string(), value);
                }
            }
        }

        // Plain decoding additionally rejects relative AbsolutePathBuf values;
        // retain that API validation rather than silently broaden accepted input.
        validate_config(user_config.clone()).map_err(|err| {
            ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigValidationError,
                format!("Invalid configuration: {err}"),
            )
        })?;
        let user_config_toml =
            deserialize_config_toml_with_base(user_config.clone(), self.codex_home()).map_err(
                |err| {
                    ConfigManagerError::write(
                        ConfigWriteErrorCode::ConfigValidationError,
                        format!("Invalid configuration: {err}"),
                    )
                },
            )?;
        validate_feature_requirements_for_config_toml(
            &user_config_toml,
            layers.requirements().feature_requirements.as_ref(),
        )
        .map_err(|err| {
            ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigValidationError,
                format!("Invalid configuration: {err}"),
            )
        })?;
        let updated_layers = layers.with_user_config(&allowed_path, user_config);
        validate_config(updated_layers.effective_config())
            .map_err(|err| err.to_string())
            .and_then(validate_effective_model_provider)
            .map_err(|err| {
                ConfigManagerError::write(
                    ConfigWriteErrorCode::ConfigValidationError,
                    format!("Invalid configuration: {err}"),
                )
            })?;

        let builder = ConfigEditsBuilder::for_config_path(allowed_path.as_path())
            .with_edits(config_edits)
            .with_expected_version(writer_expected_version);
        let manager = self.clone();
        let observation = codex_protocol::timing::client_probe::instance();
        codex_protocol::timing::client_probe::record(710, observation, 0, 0, 0, [0; 4]);
        // Acquire the file lock and prepare the edit without holding the policy
        // or auth read fence. Recheck the epoch before committing, with the file
        // lock still held, so a policy change during staging cannot authorize it.
        let committed_config = tokio::task::spawn_blocking(move || {
            codex_protocol::timing::client_probe::record(711, observation, 0, 0, 0, [0; 4]);
            manager.with_current_policy(policy_generation, || ())?;
            let prepared = builder.prepare_blocking_with_config();
            manager.commit_config_with_current_policy(policy_generation, || {
                prepared.and_then(|commit| commit())
            })
        })
            .await
            .map_err(|err| ConfigManagerError::io("config persistence task failed", std::io::Error::other(err)))?
            .map_err(|err| ConfigManagerError::io("configuration policy changed before commit", err))?
            .map_err(|err| ConfigManagerError::anyhow("failed to persist config.toml", err))?;
        let Some(committed_config) = committed_config else {
            return Err(ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigVersionConflict,
                "Configuration was modified since last read. Fetch latest version and retry.",
            ));
        };

        codex_protocol::timing::client_probe::record(712, observation, 0, 0, 0, [0; 4]);

        // The locked writer projected the exact serialized commit as the loader
        // sees it. No unlocked or fallible reload follows.
        let committed_version = codex_config::version_for_toml(&committed_config);
        let updated_layers = layers.with_user_config(&allowed_path, committed_config);
        let effective = updated_layers.effective_config();
        let overridden = first_overridden_edit(&updated_layers, &effective, &parsed_segments);
        let status = overridden
            .as_ref()
            .map(|_| WriteStatus::OkOverridden)
            .unwrap_or(WriteStatus::Ok);

        Ok(ConfigWriteResponse {
            status,
            version: committed_version,
            file_path: provided_path,
            overridden_metadata: overridden,
        })
    }

    /// Loads a "thread-agnostic" config, which means the config layers do not
    /// include any in-repo .codex/ folders because there is no cwd/project root
    /// associated with this query.
    async fn load_thread_agnostic_config(&self) -> std::io::Result<ConfigLayerStack> {
        self.load_config_layers(/*cwd*/ None).await
    }
}

fn parse_explain_paths(paths: &[String]) -> Result<BTreeMap<&str, Vec<String>>, String> {
    if !(1..=16).contains(&paths.len()) {
        return Err("explainPaths requires 1–16 paths".to_string());
    }
    paths
        .iter()
        .map(|path| parse_key_path(path).map(|segments| (path.as_str(), segments)))
        .collect()
}

/// Explain decisions only. Even losing/disabled layers may contain credentials;
/// never serialize their values, path-bearing source metadata, or versions.
fn explain_config_paths(
    stack: &ConfigLayerStack,
    paths: &BTreeMap<&str, Vec<String>>,
    cwd: Option<&Path>,
) -> BTreeMap<String, JsonValue> {
    let layers = stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ true,
    );
    let mut traces = vec![(Vec::<JsonValue>::new(), None::<usize>); paths.len()];
    let mut effective = TomlValue::Table(toml::map::Map::new());

    for (ordinal, layer) in layers.into_iter().enumerate() {
        let disabled = layer.is_disabled();
        if !disabled {
            // Replay the production merge so ancestor and array replacements
            // remove earlier leaves, and mixed feature types normalize correctly.
            codex_config::merge_toml_values(&mut effective, &layer.config);
        }
        for (segments, (steps, winner)) in paths.values().zip(&mut traces) {
            let declared = value_at_semantic_path(&layer.config, segments);
            let state = if disabled {
                if declared.is_none() {
                    continue;
                }
                "disabled"
            } else {
                let present = value_at_semantic_path(&effective, segments).is_some();
                let state = match (declared.is_some(), present, winner.is_some()) {
                    (true, true, _) => "won",
                    (_, false, true) => "removed",
                    _ => continue,
                };
                // A current leaf has a supplying step. A disabled layer never
                // changes it; a structural replacement clears it.
                if let Some(previous) = *winner {
                    steps[previous]["state"] = json!("overridden");
                }
                *winner = (state == "won").then_some(steps.len());
                state
            };
            steps.push(json!({
                "layer": ordinal + 1,
                "source": provenance_layer_kind(&layer.name),
                "state": state,
                "value": declared.map(|value| provenance_value(segments, value)),
            }));
        }
    }

    paths
        .iter()
        .zip(traces)
        .map(|((path, segments), (mut steps, _))| {
            let (resolution, fallback) = match value_at_semantic_path(&effective, segments) {
                Some(value) if value.is_table() => {
                    // Tables can merge across layers; arrays are replaced by a single supplier.
                    for step in &mut steps {
                        if step["state"] == "won" || step["state"] == "overridden" {
                            step["state"] = json!("containerCandidate");
                        }
                    }
                    ("container", None)
                }
                Some(_) => ("layer", None),
                None if segments.as_slice() == ["sqlite_home"] => {
                    let cwd = cwd
                        .map(Path::to_path_buf)
                        .or_else(|| std::env::current_dir().ok());
                    match cwd {
                        Some(cwd) if codex_core::config::sqlite_home_environment_applies(&cwd) => {
                            ("environment", Some("CODEX_SQLITE_HOME"))
                        }
                        Some(_) => ("default", Some("codexHome")),
                        None => ("unresolved", None),
                    }
                }
                None if segments.as_slice() == ["log_dir"] => ("default", Some("codexHomeLog")),
                None => ("notConfigured", None),
            };
            if let Some(source) = fallback {
                steps.push(json!({"source": source, "state": "won", "value": "[REDACTED]"}));
            }
            (path.to_string(), json!({"resolution": resolution, "steps": steps}))
        })
        .collect()
}

fn provenance_value(segments: &[String], value: &TomlValue) -> JsonValue {
    // Only allowlisted scalar settings with the expected type can reach the response.
    match segments {
        [key]
            if matches!(
                key.as_str(),
                "model_context_window" | "model_auto_compact_token_limit"
            ) =>
        {
            value.as_integer().map(JsonValue::from)
        }
        [analytics, enabled] if analytics == "analytics" && enabled == "enabled" => {
            value.as_bool().map(JsonValue::from)
        }
        _ => None,
    }
    .unwrap_or_else(|| json!("[REDACTED]"))
}

fn provenance_layer_kind(source: &ConfigLayerSource) -> &'static str {
    match source {
        ConfigLayerSource::Mdm { .. } => "mdm",
        ConfigLayerSource::System { .. } => "system",
        ConfigLayerSource::CloudBaseline { .. } => "cloudBaseline",
        ConfigLayerSource::EnterpriseManaged { .. } => "enterpriseManaged",
        ConfigLayerSource::CloudSystemOverlay { .. } => "cloudSystemOverlay",
        ConfigLayerSource::User { profile: Some(_), .. } => "userProfile",
        ConfigLayerSource::User { .. } => "user",
        ConfigLayerSource::Project { .. } => "project",
        ConfigLayerSource::SessionFlags => "sessionFlags",
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. } => "legacyManagedConfig",
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => "legacyManagedMdm",
    }
}

async fn read_raw_user_config(
    config_toml: &AbsolutePathBuf,
) -> Result<TomlValue, ConfigManagerError> {
    let SymlinkWritePaths {
        read_path,
        write_path: _,
    } = resolve_symlink_write_paths(config_toml.as_path())
        .map_err(|err| ConfigManagerError::io("failed to resolve user config path", err))?;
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

pub fn parse_key_path(path: &str) -> Result<Vec<String>, String> {
    const MAX_KEY_PATH_BYTES: usize = 4096;
    const MAX_KEY_PATH_SEGMENTS: usize = 64;
    if path.len() > MAX_KEY_PATH_BYTES {
        return Err(format!("keyPath must not exceed {MAX_KEY_PATH_BYTES} bytes"));
    }
    if path.trim().is_empty() {
        return Err("keyPath must not be empty".to_string());
    }

    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut chars = path.chars();
    let mut quoted = false;
    let mut quote_closed = false;

    // Split on dots unless they appear inside a quoted segment. Bare segments
    // intentionally stay permissive so existing paths like `sample@catalog`
    // remain valid.
    while let Some(ch) = chars.next() {
        if quote_closed && ch != '.' {
            return Err("quoted keyPath segment must be followed by a dot or end of input".to_string());
        }
        match ch {
            '"' if segment.is_empty() && !quoted => quoted = true,
            '"' if quoted => {
                quoted = false;
                quote_closed = true;
            }
            '\\' if quoted => {
                // Quoted segments may escape punctuation that would otherwise
                // participate in parsing, such as `.` or `"`.
                let Some(escaped) = chars.next() else {
                    return Err("unterminated escape in keyPath".to_string());
                };
                segment.push(escaped);
            }
            '.' if !quoted => {
                if segment.is_empty() {
                    return Err("keyPath segments must not be empty".to_string());
                }
                segments.push(std::mem::take(&mut segment));
                if segments.len() >= MAX_KEY_PATH_SEGMENTS {
                    return Err(format!("keyPath must not exceed {MAX_KEY_PATH_SEGMENTS} segments"));
                }
                quote_closed = false;
            }
            '"' => return Err("invalid quoted keyPath segment".to_string()),
            _ => segment.push(ch),
        }
    }

    if quoted {
        return Err("unterminated quoted keyPath segment".to_string());
    }
    if segment.is_empty() {
        return Err("keyPath segments must not be empty".to_string());
    }

    segments.push(segment);
    Ok(segments)
}

#[derive(Debug)]
enum MergeError {
    Validation(String),
}

fn apply_merge(
    root: &mut TomlValue,
    segments: &[String],
    value: Option<&TomlValue>,
    strategy: MergeStrategy,
) -> Result<bool, MergeError> {
    // Reads support array indices, but this write API only mutates table keys.
    // Reject traversal before the special table-upsert path can normalize an
    // array into a different tree and before no-op elimination can hide it.
    let mut ancestor = &*root;
    for segment in segments {
        match ancestor {
            TomlValue::Array(_) => return Err(MergeError::Validation(
                "array-element keyPath mutations are not supported; replace the array instead".to_string(),
            )),
            TomlValue::Table(table) => match table.get(segment) {
                Some(next) => ancestor = next,
                None => break,
            },
            _ => break,
        }
    }
    let Some(value) = value else {
        return clear_path(root, segments);
    };

    let Some((last, parents)) = segments.split_last() else {
        return Err(MergeError::Validation(
            "keyPath must not be empty".to_string(),
        ));
    };

    if last == "enabled"
        && is_multi_agent_v2_feature_path(parents)
        && value.as_bool().is_some()
        && value_at_path(root, parents).is_some_and(|feature| feature.as_bool().is_some())
    {
        return apply_merge(root, parents, Some(value), strategy);
    }

    let existing = value_at_path(root, segments);
    let preserves_feature_shape = is_multi_agent_v2_feature_path(segments)
        && matches!(
            (existing, value),
            (Some(TomlValue::Table(_)), TomlValue::Boolean(_))
                | (Some(TomlValue::Boolean(_)), TomlValue::Table(_))
        );
    if preserves_feature_shape
        || matches!(strategy, MergeStrategy::Upsert)
            && matches!(existing, Some(TomlValue::Table(_)))
            && matches!(value, TomlValue::Table(_))
    {
        // Merge at the real config root, not at an opaque subtree that happens
        // to contain keys named features.multi_agent_v2.
        merge_owned_config_values(root, sparse_overlay(segments, value));
        return Ok(true);
    }

    let mut current = root;

    for (index, segment) in parents.iter().enumerate() {
        normalize_multi_agent_v2_feature_value(&parents[..index], current);
        match current {
            TomlValue::Table(table) => {
                current = table
                    .entry(segment.clone())
                    .or_insert_with(|| TomlValue::Table(toml::map::Map::new()));
            }
            _ => {
                return Err(MergeError::Validation("cannot set value on non-table parent".to_string()));
            }
        }
    }

    normalize_multi_agent_v2_feature_value(parents, current);
    let table = current.as_table_mut().ok_or_else(|| {
        MergeError::Validation("cannot set value on non-table parent".to_string())
    })?;

    let changed = table.get(last) != Some(value);
    table.insert(last.clone(), value.clone());
    Ok(changed)
}

fn sparse_overlay(segments: &[String], value: &TomlValue) -> TomlValue {
    segments.iter().rev().fold(value.clone(), |value, segment| {
        TomlValue::Table(toml::map::Map::from_iter([(segment.clone(), value)]))
    })
}

fn clear_path(root: &mut TomlValue, segments: &[String]) -> Result<bool, MergeError> {
    let Some((last, parents)) = segments.split_last() else {
        return Err(MergeError::Validation(
            "keyPath must not be empty".to_string(),
        ));
    };

    if last == "enabled"
        && is_multi_agent_v2_feature_path(parents)
        && value_at_path(root, parents).is_some_and(|value| value.as_bool().is_some())
    {
        return clear_path(root, parents);
    }

    let mut current = root;
    for segment in parents {
        match current {
            TomlValue::Table(table) => {
                let Some(next) = table.get_mut(segment) else {
                    return Ok(false);
                };
                current = next;
            }
            TomlValue::Array(_) => return Err(MergeError::Validation(
                "array-element keyPath mutations are not supported; replace the array instead".to_string(),
            )),
            _ => return Ok(false),
        }
    }

    let Some(parent) = current.as_table_mut() else {
        if current.is_array() {
            return Err(MergeError::Validation(
                "array-element keyPath mutations are not supported; replace the array instead".to_string(),
            ));
        }
        return Ok(false);
    };

    Ok(parent.remove(last).is_some())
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

fn validate_config(value: TomlValue) -> Result<ConfigToml, toml::de::Error> {
    let config: ConfigToml = value.try_into()?;
    config.validate_context_limits().map_err(<toml::de::Error as serde::de::Error>::custom)?;
    Ok(config)
}

fn value_at_path<'a>(root: &'a TomlValue, segments: &[String]) -> Option<&'a TomlValue> {
    let mut current = root;
    for segment in segments {
        match current {
            TomlValue::Table(table) => {
                current = table.get(segment)?;
            }
            TomlValue::Array(items) => {
                let idx = segment.parse::<i64>().ok()?;
                let idx = usize::try_from(idx).ok()?;
                current = items.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn value_at_semantic_path<'a>(root: &'a TomlValue, segments: &[String]) -> Option<&'a TomlValue> {
    value_at_path(root, segments).or_else(|| {
        let (field, parents) = segments.split_last()?;
        if field != "enabled" || !is_multi_agent_v2_feature_path(parents) {
            return None;
        }
        let feature = value_at_path(root, parents)?;
        feature.as_bool().is_some().then_some(feature)
    })
}

fn override_message(layer: &ConfigLayerSource) -> String {
    match layer {
        ConfigLayerSource::Mdm { domain, key: _ } => {
            format!("Overridden by managed policy (MDM): {domain}")
        }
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
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { file } => {
            format!(
                "Overridden by legacy managed_config.toml: {}",
                file.display()
            )
        }
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => {
            "Overridden by legacy managed configuration from MDM".to_string()
        }
    }
}

fn record_edit_paths(
    edits: &mut Vec<Vec<String>>,
    segments: &mut Vec<String>,
    value: Option<&TomlValue>,
    upsert: bool,
) {
    // Upsert inherits existing siblings. Use only the request's leaves, never
    // the final merged table, to choose which settings can be overridden.
    if upsert && let Some(TomlValue::Table(table)) = value {
        for (key, child) in table {
            segments.push(key.clone());
            record_edit_paths(edits, segments, Some(child), upsert);
            segments.pop();
        }
        return;
    }

    if is_multi_agent_v2_feature_path(segments) && value.is_some_and(|value| value.is_bool()) {
        segments.push("enabled".to_string());
        edits.push(segments.clone());
        segments.pop();
    } else {
        edits.push(segments.clone());
    }
}

fn compute_override_metadata(
    layers: &ConfigLayerStack,
    effective: &TomlValue,
    segments: &[String],
) -> Option<OverriddenMetadata> {
    let user_layer = layers.get_active_user_layer()?;
    let user_value = value_at_semantic_path(&user_layer.config, segments);
    let effective_value = value_at_semantic_path(effective, segments);

    // Table merges inherit unrelated lower-precedence leaves. Only requested
    // user leaves that actually differ can be overridden, not the whole table.
    if let Some(TomlValue::Table(table)) = user_value {
        return table.keys().find_map(|key| {
            let mut leaf = segments.to_vec();
            leaf.push(key.clone());
            compute_override_metadata(layers, effective, &leaf)
        });
    }

    if user_value.is_some() && user_value == effective_value {
        return None;
    }

    if user_value.is_none() && effective_value.is_none() {
        return None;
    }

    let overriding_layer = find_effective_layer(layers, segments)?;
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

    Some(OverriddenMetadata {
        message,
        overriding_layer: config_layer_metadata_to_api(overriding_layer),
        effective_value,
    })
}

/// Replaces OTEL exporter header values (for example `Authorization`) in a public
/// config projection; names, endpoints, protocol and TLS fields are kept.
fn redact_otel_exporter_headers(otel: &mut JsonValue) {
    for field in ["exporter", "trace_exporter", "metrics_exporter"] {
        let Some(exporter) = otel.get_mut(field).and_then(JsonValue::as_object_mut) else {
            continue;
        };
        for settings in exporter.values_mut() {
            let Some(headers) = settings.get_mut("headers").and_then(JsonValue::as_object_mut)
            else {
                continue;
            };
            for value in headers.values_mut() {
                *value = JsonValue::String(OTEL_HEADER_PLACEHOLDER.to_string());
            }
        }
    }
}

const OTEL_HEADER_PLACEHOLDER: &str = "[REDACTED]";

/// A client that writes back a redacted read projection must not replace a
/// stored exporter credential with the placeholder: keep the stored user value,
/// and reject a placeholder that has no stored value to stand for.
fn restore_redacted_otel_headers(config: &mut TomlValue, stored: &TomlValue) -> Result<(), String> {
    let Some(otel) = config.get_mut("otel").and_then(TomlValue::as_table_mut) else {
        return Ok(());
    };
    for field in ["exporter", "trace_exporter", "metrics_exporter"] {
        let Some(exporter) = otel.get_mut(field).and_then(TomlValue::as_table_mut) else {
            continue;
        };
        for (kind, settings) in exporter.iter_mut() {
            let Some(headers) = settings.get_mut("headers").and_then(TomlValue::as_table_mut)
            else {
                continue;
            };
            for (name, value) in headers.iter_mut() {
                if value.as_str() != Some(OTEL_HEADER_PLACEHOLDER) {
                    continue;
                }
                let stored_value = stored
                    .get("otel")
                    .and_then(|otel| otel.get(field))
                    .and_then(|exporter| exporter.get(kind.as_str()))
                    .and_then(|settings| settings.get("headers"))
                    .and_then(|headers| headers.get(name.as_str()));
                let Some(stored_value) = stored_value else {
                    return Err(format!(
                        "otel.{field}.{kind}.headers.{name} is the redaction placeholder \
                         {OTEL_HEADER_PLACEHOLDER}; send the header value or omit the header"
                    ));
                };
                *value = stored_value.clone();
            }
        }
    }
    Ok(())
}

fn first_overridden_edit(
    layers: &ConfigLayerStack,
    effective: &TomlValue,
    edits: &[Vec<String>],
) -> Option<OverriddenMetadata> {
    for segments in edits {
        if let Some(meta) = compute_override_metadata(layers, effective, segments) {
            return Some(meta);
        }
    }
    None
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
        if let Some(meta) = value_at_semantic_path(&layer.config, segments).map(|_| layer.metadata()) {
            return Some(meta);
        }
    }

    None
}

