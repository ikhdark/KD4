//! Owns deciding which config layer supplied the value that failed to decode.

use std::io;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde_path_to_error::Path as SerdePath;
use serde_path_to_error::Segment as SerdeSegment;
use toml::Value as TomlValue;
use toml_edit::Document;

use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::ConfigLayerStack;
use crate::format_config_layer_source;
use super::ConfigError;
use super::io_error_from_config_error;
use super::source_location::TomlNode;
use super::source_location::map_child;
use super::source_location::named_feature_for_error;
use super::source_location::seq_child;
use super::source_location::text_range_from_span;

impl ConfigLayerStack {
    /// Deserialize the merged view, attributing a failure only to a layer that
    /// supplies the value at the failing Serde path.
    pub fn deserialize_effective_config<T: DeserializeOwned>(&self) -> io::Result<T> {
        deserialize_layered_config(
            self.effective_config(),
            || self.layers_high_to_low(),
            None,
            None,
        )
    }
}

/// `layers` must be in highest-precedence-first order. An additional synthetic
/// override participating in `value` shadows these layers but has no source text.
pub(crate) fn deserialize_layered_config<'a, T: DeserializeOwned, I>(
    value: TomlValue,
    layers: impl FnOnce() -> I,
    path_prefix: Option<&str>,
    synthetic_override: Option<&TomlValue>,
) -> io::Result<T>
where
    I: IntoIterator<Item = &'a ConfigLayerEntry>,
{
    serde_path_to_error::deserialize(value).map_err(|err| {
        let message = err.inner().message();
        let diagnostic = config_error_path(err.path(), message, path_prefix).and_then(|path| {
            config_error_for_layered_path(
                layers(),
                synthetic_override,
                &path,
                message,
                crate::CONFIG_TOML_FILE,
            )
        });
        let source = err.into_inner();
        match diagnostic {
            Some(error) => {
                io_error_from_config_error(io::ErrorKind::InvalidData, error, Some(source))
            }
            None => io::Error::new(io::ErrorKind::InvalidData, source),
        }
    })
}

#[derive(Clone, Copy)]
pub(crate) enum ConfigPathSegment<'a> {
    Key(&'a str),
    Index(usize),
}

fn config_error_path<'a>(
    path: &'a SerdePath,
    message: &'a str,
    prefix: Option<&'a str>,
) -> Option<Vec<ConfigPathSegment<'a>>> {
    let mut segments = Vec::new();
    segments.extend(prefix.map(ConfigPathSegment::Key));
    for segment in path.iter() {
        segments.push(match segment {
            SerdeSegment::Map { key } | SerdeSegment::Enum { variant: key } => {
                ConfigPathSegment::Key(key)
            }
            SerdeSegment::Seq { index } => ConfigPathSegment::Index(*index),
            SerdeSegment::Unknown => return None,
        });
    }
    // Custom errors from the flattened FeaturesToml entries are reported on
    // the containing table. Only use the key named by the effective error:
    // the first non-boolean value might be a valid structured feature.
    if matches!(segments.last(), Some(ConfigPathSegment::Key("features")))
        && let Some(feature) = named_feature_for_error(message)
    {
        segments.push(ConfigPathSegment::Key(feature));
    }
    (!segments.is_empty()).then_some(segments)
}

enum LayerValueMatch {
    // The target can still come from a lower table.
    Absent,
    // A replacement ancestor cut off lower layers.
    Blocked,
    Found { may_merge: bool },
}

fn layer_value_at_path(value: &TomlValue, path: &[ConfigPathSegment<'_>]) -> LayerValueMatch {
    let mut value = value;
    let mut inside_array = false;
    for segment in path {
        value = match (segment, value) {
            (ConfigPathSegment::Key(key), TomlValue::Table(table)) => match table.get(*key) {
                Some(value) => value,
                None if inside_array => return LayerValueMatch::Blocked,
                None => return LayerValueMatch::Absent,
            },
            (ConfigPathSegment::Index(position), TomlValue::Array(array)) => {
                inside_array = true;
                match array.get(*position) {
                    Some(value) => value,
                    None => return LayerValueMatch::Blocked,
                }
            }
            _ => return LayerValueMatch::Blocked,
        };
    }
    LayerValueMatch::Found {
        may_merge: !inside_array && value.is_table(),
    }
}

pub(crate) fn config_error_for_layered_path<'a>(
    layers: impl IntoIterator<Item = &'a ConfigLayerEntry>,
    synthetic_override: Option<&TomlValue>,
    path: &[ConfigPathSegment<'_>],
    message: &str,
    config_toml_file: &str,
) -> Option<ConfigError> {
    if synthetic_override.is_some_and(|overlay| {
        !matches!(layer_value_at_path(overlay, path), LayerValueMatch::Absent)
    }) {
        return None;
    }
    let mut winner = None;
    for layer in layers {
        if layer.is_disabled() {
            continue;
        }
        match layer_value_at_path(&layer.config, path) {
            LayerValueMatch::Absent => continue,
            LayerValueMatch::Blocked => break,
            LayerValueMatch::Found { may_merge } => {
                if winner.is_some() {
                    // Two contributing tables cannot uniquely locate a
                    // container-level error (for example, a missing field).
                    if may_merge {
                        return None;
                    }
                    break;
                }
                winner = Some(layer);
                if !may_merge {
                    break;
                }
            }
        }
    }

    let layer = winner?;
    if matches!(path.first(), Some(ConfigPathSegment::Key("hooks")))
        && let ConfigLayerSource::Project { dot_codex_folder } = &layer.name
        && layer.hooks_config_folder().as_ref() != Some(dot_codex_folder)
    {
        // A linked worktree's effective hooks can come from the root checkout,
        // not from the worktree TOML text retained on this layer.
        return None;
    }

    // A winning synthetic or transformed value without a matching raw node
    // cannot be located. Never fall back to a shadowed layer.
    let contents = layer.raw_toml_source()?;
    let doc = contents.parse::<Document<String>>().ok()?;
    let mut node = TomlNode::Item(doc.as_item());
    for segment in path {
        node = match segment {
            ConfigPathSegment::Key(key) => map_child(&node, key)?,
            ConfigPathSegment::Index(index) => seq_child(&node, *index)?,
        };
    }
    let range = text_range_from_span(contents.as_ref(), node.span()?);
    let source = config_path_for_layer(layer, config_toml_file).unwrap_or_else(|| {
        PathBuf::from(format_config_layer_source(&layer.name, config_toml_file))
    });
    Some(ConfigError::new(source, range, message).with_source(contents.clone()))
}

fn config_path_for_layer(layer: &ConfigLayerEntry, config_toml_file: &str) -> Option<PathBuf> {
    match &layer.name {
        ConfigLayerSource::System { file } => Some(file.to_path_buf()),
        ConfigLayerSource::User { file, .. } => Some(file.to_path_buf()),
        ConfigLayerSource::Project { dot_codex_folder } => {
            Some(dot_codex_folder.as_path().join(config_toml_file))
        }
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { file } => Some(file.to_path_buf()),
        ConfigLayerSource::CloudBaseline { .. }
        | ConfigLayerSource::EnterpriseManaged { .. }
        | ConfigLayerSource::CloudSystemOverlay { .. }
        | ConfigLayerSource::SessionFlags => None,
    }
}
