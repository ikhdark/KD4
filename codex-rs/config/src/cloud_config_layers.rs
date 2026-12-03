//! Conversion from cloud-delivered config TOML fragments into config stack layers.
//!
//! Backend fragments arrive in backend priority order. This module parses each
//! fragment, resolves relative path fields against the cloud config base
//! directory, and returns layers in `ConfigLayerStack` order.

use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::TomlValue;
use crate::loader::resolve_relative_paths_in_config_toml;
use crate::strict_config::config_error_from_ignored_config_layer_toml_value_fields_for_source_name;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use serde::Deserialize;
use serde::Serialize;
use std::fmt;
use std::io;
use std::sync::Arc;
use thiserror::Error;

/// Config fragment delivered by the cloud config bundle.
///
/// The bundle orders fragments from highest precedence to lowest precedence.
/// This module returns config layers in stack order within their delivery tier.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CloudConfigFragment {
    pub id: String,
    pub name: String,
    pub contents: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudConfigFragmentSource {
    pub id: String,
    pub name: String,
}

impl fmt::Display for CloudConfigFragmentSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name, self.id)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CloudConfigLayerError {
    #[error("failed to parse cloud config fragment {fragment}: {message}")]
    Parse {
        fragment: CloudConfigFragmentSource,
        message: String,
    },
    #[error("invalid cloud config fragment {fragment}: {message}")]
    Invalid {
        fragment: CloudConfigFragmentSource,
        message: String,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum CloudConfigTier {
    Baseline,
    EnterpriseManaged,
    SystemOverlay,
}

pub fn cloud_config_layers_from_fragments(
    fragments: impl IntoIterator<Item = CloudConfigFragment>,
    base_dir: &AbsolutePathBuf,
) -> Result<Vec<ConfigLayerEntry>, CloudConfigLayerError> {
    cloud_config_layers_from_fragments_for_tier(
        fragments,
        base_dir,
        CloudConfigTier::EnterpriseManaged,
        /*strict_config*/ false,
    )
}

pub(crate) fn cloud_config_layers_from_fragments_for_tier(
    fragments: impl IntoIterator<Item = CloudConfigFragment>,
    base_dir: &AbsolutePathBuf,
    tier: CloudConfigTier,
    strict_config: bool,
) -> Result<Vec<ConfigLayerEntry>, CloudConfigLayerError> {
    cloud_config_layers_from_inputs_for_tier(
        fragments.into_iter().map(|fragment| (fragment.id, fragment.name, fragment.contents)),
        base_dir,
        tier,
        strict_config,
    )
}

pub(crate) fn cloud_config_layers_from_shared_fragments_for_tier(
    fragments: &[CloudConfigFragment],
    base_dir: &AbsolutePathBuf,
    tier: CloudConfigTier,
    strict_config: bool,
) -> Result<Vec<ConfigLayerEntry>, CloudConfigLayerError> {
    cloud_config_layers_from_inputs_for_tier(
        fragments.iter().map(|fragment| {
            (fragment.id.clone(), fragment.name.clone(), fragment.contents.as_str())
        }),
        base_dir,
        tier,
        strict_config,
    )
}

pub(crate) fn cloud_config_layers_from_inputs_for_tier<R: AsRef<str> + Into<Arc<str>>>(
    fragments: impl IntoIterator<Item = (String, String, R)>,
    base_dir: &AbsolutePathBuf,
    tier: CloudConfigTier,
    strict_config: bool,
) -> Result<Vec<ConfigLayerEntry>, CloudConfigLayerError> {
    let mut layers = Vec::new();
    for (id, name, raw_toml) in fragments {
        let source_ref = || CloudConfigFragmentSource {
            id: id.clone(),
            name: name.clone(),
        };
        let value: TomlValue =
            toml::from_str(raw_toml.as_ref()).map_err(|err| CloudConfigLayerError::Parse {
                fragment: source_ref(),
                message: err.to_string(),
            })?;
        let source_name = format!("{name} ({id})");
        let value = crate::loader::migrate_config_toml_for_source(value, &source_name)
            .map_err(|err| CloudConfigLayerError::Invalid {
                fragment: source_ref(),
                message: err.to_string(),
            })?;
        if strict_config {
            let _guard = AbsolutePathBufGuard::new(base_dir.as_path());
            if let Some(config_error) =
                config_error_from_ignored_config_layer_toml_value_fields_for_source_name(
                    &source_name,
                    raw_toml.as_ref(),
                    value.clone(),
                )
            {
                return Err(CloudConfigLayerError::Invalid {
                    fragment: source_ref(),
                    message: config_error.message,
                });
            }
        }
        let resolved =
            resolve_relative_paths_in_config_toml(value, base_dir.as_path()).map_err(|err| {
                CloudConfigLayerError::Invalid {
                    fragment: source_ref(),
                    message: err.to_string(),
                }
            })?;
        let source = match tier {
            CloudConfigTier::Baseline => ConfigLayerSource::CloudBaseline { id, name },
            CloudConfigTier::EnterpriseManaged => ConfigLayerSource::EnterpriseManaged { id, name },
            CloudConfigTier::SystemOverlay => ConfigLayerSource::CloudSystemOverlay { id, name },
        };
        layers.push(ConfigLayerEntry::new_with_raw_toml(
            source,
            resolved,
            raw_toml,
            base_dir.clone(),
        ));
    }

    // Bundle fragments arrive highest-priority first, while ConfigLayerStack
    // folds lowest-priority to highest-priority.
    layers.reverse();
    Ok(layers)
}

impl From<CloudConfigLayerError> for io::Error {
    fn from(error: CloudConfigLayerError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}
