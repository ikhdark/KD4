mod otel_headers;
mod provenance;
mod write;

use self::otel_headers::redact_otel_exporter_headers;
use self::provenance::explain_config_paths;
use self::provenance::parse_explain_paths;
use crate::config_layer::config_layer_metadata_to_api;
use crate::config_layer::config_layer_to_api;
use crate::config_manager::ConfigManager;
use codex_app_server_protocol_types::Config as ApiConfig;
use codex_app_server_protocol_types::ConfigReadParams;
use codex_app_server_protocol_types::ConfigReadResponse;
use codex_app_server_protocol_types::ConfigWriteErrorCode;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::ConfigRequirementsToml;
use codex_config::config_toml::ConfigToml;
use codex_core::config::resolve_configured_features;
use codex_features::Features;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use std::path::PathBuf;
use thiserror::Error;
use toml::Value as TomlValue;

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

        let (effective_config_toml, mut features) =
            resolve_read_config(&layers).inspect_err(|_| candidate.reject_loaded_candidate())?;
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

    /// Loads a "thread-agnostic" config, which means the config layers do not
    /// include any in-repo .codex/ folders because there is no cwd/project root
    /// associated with this query.
    async fn load_thread_agnostic_config(&self) -> std::io::Result<ConfigLayerStack> {
        self.load_config_layers(/*cwd*/ None).await
    }
}

// Only invalid layer content should reject the loaded candidate, not a failure
// to project an otherwise valid configuration into the wire format.
fn resolve_read_config(
    layers: &ConfigLayerStack,
) -> Result<(ConfigToml, Features), ConfigManagerError> {
    let config: ConfigToml = layers
        .effective_config()
        .try_into()
        .map_err(|err| ConfigManagerError::toml("invalid configuration", err))?;
    let features =
        resolve_configured_features(&config, layers.requirements().feature_requirements.as_ref())
            .map_err(|err| ConfigManagerError::io("failed to resolve configuration features", err))?;
    Ok((config, features))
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
