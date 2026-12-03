//! Helpers for mapping config parse/validation failures to file locations and
//! rendering them in a user-friendly way.

use crate::ConfigLayerEntry;
use crate::ConfigLayerSource;
use crate::ConfigLayerStack;
use crate::format_config_layer_source;
pub use codex_execpolicy::TextPosition;
pub use codex_execpolicy::TextRange;
use serde::de::DeserializeOwned;
use serde_path_to_error::Path as SerdePath;
use serde_path_to_error::Segment as SerdeSegment;
use std::fmt;
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use toml::Value as TomlValue;
use toml_edit::Document;
use toml_edit::Item;
use toml_edit::Table;
use toml_edit::Value;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub path: PathBuf,
    pub range: TextRange,
    pub message: String,
    source: Option<std::sync::Arc<str>>,
}

impl ConfigError {
    pub fn new(path: PathBuf, range: TextRange, message: impl Into<String>) -> Self {
        Self {
            path,
            range,
            message: message.into(),
            source: None,
        }
    }
    pub(crate) fn with_source(mut self, contents: impl Into<std::sync::Arc<str>>) -> Self {
        self.source = Some(contents.into());
        self
    }
}

#[derive(Debug)]
pub struct ConfigLoadError {
    error: ConfigError,
    source: Option<toml::de::Error>,
}

impl ConfigLoadError {
    pub fn new(error: ConfigError, source: Option<toml::de::Error>) -> Self {
        Self { error, source }
    }

    pub fn config_error(&self) -> &ConfigError {
        &self.error
    }
}

impl fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (message, ellipsis, message_end) = bounded_error_message(&self.error.message);
        write!(
            f,
            "{}:{}:{}: {message}{ellipsis}{message_end}",
            self.error.path.display(),
            self.error.range.start.line,
            self.error.range.start.column
        )
    }
}

impl std::error::Error for ConfigLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|err| err as &dyn std::error::Error)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ConfigDiagnosticSource<'a> {
    Path(&'a Path),
    DisplayName(&'a str),
}

impl ConfigDiagnosticSource<'_> {
    pub(crate) fn to_path_buf(self) -> PathBuf {
        match self {
            ConfigDiagnosticSource::Path(path) => path.to_path_buf(),
            ConfigDiagnosticSource::DisplayName(name) => PathBuf::from(name),
        }
    }
}

pub fn io_error_from_config_error(
    kind: io::ErrorKind,
    error: ConfigError,
    source: Option<toml::de::Error>,
) -> io::Error {
    io::Error::new(kind, ConfigLoadError::new(error, source))
}

pub fn config_error_from_toml(
    path: impl AsRef<Path>,
    contents: &str,
    err: toml::de::Error,
) -> ConfigError {
    config_error_from_toml_for_source(ConfigDiagnosticSource::Path(path.as_ref()), contents, err)
}

pub(crate) fn config_error_from_toml_for_source(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
    err: toml::de::Error,
) -> ConfigError {
    let range = err
        .span()
        .map(|span| text_range_from_span(contents, span))
        .unwrap_or_else(default_range);
    ConfigError::new(source.to_path_buf(), range, err.message()).with_source(contents)
}

pub fn config_error_from_typed_toml<T: DeserializeOwned>(
    path: impl AsRef<Path>,
    contents: &str,
) -> Option<ConfigError> {
    config_error_from_typed_toml_for_source::<T>(
        ConfigDiagnosticSource::Path(path.as_ref()),
        contents,
    )
}

fn config_error_from_typed_toml_for_source<T: DeserializeOwned>(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
) -> Option<ConfigError> {
    let deserializer = match toml::de::Deserializer::parse(contents) {
        Ok(deserializer) => deserializer,
        Err(err) => return Some(config_error_from_toml_for_source(source, contents, err)),
    };

    let result: Result<T, _> = serde_path_to_error::deserialize(deserializer);
    match result {
        Ok(_) => None,
        Err(err) => Some(config_error_from_typed_toml_path(source, contents, err)),
    }
}

pub(crate) fn config_error_from_typed_toml_path(
    source: ConfigDiagnosticSource<'_>,
    contents: &str,
    err: serde_path_to_error::Error<toml::de::Error>,
) -> ConfigError {
    let toml_err = err.inner();
    let range = span_for_config_error(contents, err.path(), toml_err.message(), toml_err.span())
        .map(|span| text_range_from_span(contents, span))
        .unwrap_or_else(default_range);
    ConfigError::new(source.to_path_buf(), range, toml_err.message()).with_source(contents)
}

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

pub async fn first_layer_config_error<T: DeserializeOwned>(
    layers: &ConfigLayerStack,
    config_toml_file: &str,
) -> Option<ConfigError> {
    let err = serde_path_to_error::deserialize::<_, T>(layers.effective_config()).err()?;
    let path = config_error_path(err.path(), err.inner().message(), None)?;
    config_error_for_layered_path(
        layers.layers_high_to_low(),
        None,
        &path,
        err.inner().message(),
        config_toml_file,
    )
}

pub async fn first_layer_config_error_from_entries<T: DeserializeOwned>(
    layers: &[ConfigLayerEntry],
    config_toml_file: &str,
) -> Option<ConfigError> {
    let enabled_layers = layers.iter().filter(|layer| !layer.is_disabled());
    let mut merged = TomlValue::Table(toml::map::Map::new());
    for layer in enabled_layers.clone() {
        crate::merge_toml_values(&mut merged, &layer.config);
    }
    let err = serde_path_to_error::deserialize::<_, T>(merged).err()?;
    let path = config_error_path(err.path(), err.inner().message(), None)?;
    config_error_for_layered_path(
        enabled_layers.rev(),
        None,
        &path,
        err.inner().message(),
        config_toml_file,
    )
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

fn named_feature_for_error(message: &str) -> Option<&str> {
    message
        .strip_prefix("feature `")
        .and_then(|rest| rest.strip_suffix("` must be a boolean"))
        .or_else(|| {
            (message == "network_proxy was removed; refusing to run without the requested network enforcement")
                .then_some("network_proxy")
        })
}

enum LayerValueMatch {
    // The target can still come from a lower table.
    Absent,
    // A replacement ancestor cut off lower layers.
    Blocked,
    Found {
        raw_path_len: usize,
        may_merge: bool,
    },
}

fn layer_value_at_path(value: &TomlValue, path: &[ConfigPathSegment<'_>]) -> LayerValueMatch {
    let mut value = value;
    let mut inside_array = false;
    for (index, segment) in path.iter().enumerate() {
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
        // The merge can turn a boolean feature into a table's enabled
        // field without replacing lower settings at other subkeys.
        if index == 1
            && let [
                ConfigPathSegment::Key("features"),
                ConfigPathSegment::Key("multi_agent_v2"),
                ConfigPathSegment::Key(key),
                ..,
            ] = path
            && value.is_bool()
        {
            return if *key == "enabled" {
                if path.len() == 3 {
                    LayerValueMatch::Found {
                        raw_path_len: 2,
                        may_merge: false,
                    }
                } else {
                    LayerValueMatch::Blocked
                }
            } else {
                LayerValueMatch::Absent
            };
        }
    }
    LayerValueMatch::Found {
        raw_path_len: path.len(),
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
            LayerValueMatch::Found {
                raw_path_len,
                may_merge,
            } => {
                if winner.is_some() {
                    // Two contributing tables cannot uniquely locate a
                    // container-level error (for example, a missing field).
                    if may_merge {
                        return None;
                    }
                    break;
                }
                if matches!(
                    path,
                    [
                        ConfigPathSegment::Key("features"),
                        ConfigPathSegment::Key("multi_agent_v2")
                    ]
                ) && layer
                    .config
                    .get("features")?
                    .get("multi_agent_v2")?
                    .is_bool()
                {
                    // This valid toggle can coexist with a lower settings
                    // table; it is not the cause of a whole-feature error.
                    return None;
                }
                winner = Some((layer, raw_path_len));
                if !may_merge {
                    break;
                }
            }
        }
    }

    let (layer, raw_path_len) = winner?;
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
    for segment in &path[..raw_path_len] {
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
        ConfigLayerSource::Mdm { .. }
        | ConfigLayerSource::CloudBaseline { .. }
        | ConfigLayerSource::EnterpriseManaged { .. }
        | ConfigLayerSource::CloudSystemOverlay { .. }
        | ConfigLayerSource::SessionFlags
        | ConfigLayerSource::LegacyManagedConfigTomlFromMdm => None,
    }
}

pub(crate) fn text_range_from_span(contents: &str, span: std::ops::Range<usize>) -> TextRange {
    let start = position_for_offset(contents, span.start);
    let end_index = if span.end > span.start {
        span.end - 1
    } else {
        span.end
    };
    let end = position_for_offset(contents, end_index);
    TextRange { start, end }
}

const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MAX_EXCERPT_CHARS: usize = 160;
const EXCERPT_CONTEXT_BEFORE: usize = 40;
const MAX_HIGHLIGHT_CHARS: usize = 80;

fn bounded_error_message(message: &str) -> (&str, &str, &str) {
    // Keep the end: deserializers often put the expected type after the value.
    const TAIL_CHARS: usize = 128;
    if let Some((head, _)) = message
        .char_indices()
        .nth(MAX_ERROR_MESSAGE_CHARS - TAIL_CHARS)
        && let Some((tail, _)) = message.char_indices().rev().nth(TAIL_CHARS - 1)
        && head < tail
    {
        (&message[..head], "…", &message[tail..])
    } else {
        (message, "", "")
    }
}

pub fn format_config_error(error: &ConfigError, contents: &str) -> String {
    let mut output = String::new();
    let start = error.range.start;
    let (message, ellipsis, message_end) = bounded_error_message(&error.message);
    let _ = writeln!(
        output,
        "{}:{}:{}: {message}{ellipsis}{message_end}",
        error.path.display(),
        start.line,
        start.column
    );

    let line_index = start.line.saturating_sub(1);
    let line = match contents.lines().nth(line_index) {
        Some(line) => line.trim_end_matches('\r'),
        None => return output.trim_end().to_string(),
    };

    let line_number = start.line;
    let gutter = line_number.checked_ilog10().unwrap_or(0) as usize + 1;
    let line_chars = line.chars().count();
    let anchor = start.column.saturating_sub(1).min(line_chars);
    let excerpt_start = anchor
        .saturating_sub(EXCERPT_CONTEXT_BEFORE)
        .min(line_chars.saturating_sub(MAX_EXCERPT_CHARS));
    let excerpt_end = (excerpt_start + MAX_EXCERPT_CHARS).min(line_chars);
    let mut boundaries = line.char_indices().map(|(offset, _)| offset);
    let start_byte = boundaries.nth(excerpt_start).unwrap_or(line.len());
    let end_byte = excerpt_end
        .checked_sub(excerpt_start + 1)
        .and_then(|offset| boundaries.nth(offset))
        .unwrap_or(line.len());
    let excerpt = &line[start_byte..end_byte];
    let leading = if excerpt_start > 0 { "…" } else { "" };
    let trailing = if excerpt_end < line_chars { "…" } else { "" };

    let _ = writeln!(output, "{:width$} |", "", width = gutter);
    let _ = writeln!(
        output,
        "{line_number:>gutter$} | {leading}{excerpt}{trailing}"
    );

    let highlight_len =
        if error.range.end.line == start.line && error.range.end.column >= start.column {
            (error.range.end.column - start.column).saturating_add(1)
        } else {
            1
        };
    let highlight_len = highlight_len
        .min(MAX_HIGHLIGHT_CHARS)
        .min(excerpt_end.saturating_sub(anchor).max(1));
    let anchor_chars = anchor - excerpt_start;
    let anchor_byte = excerpt
        .char_indices()
        .nth(anchor_chars)
        .map_or(excerpt.len(), |(offset, _)| offset);
    let highlight_end_byte = excerpt
        .char_indices()
        .nth(anchor_chars + highlight_len)
        .map_or(excerpt.len(), |(offset, _)| offset);
    let gutter_end = gutter + " | ".len();
    let excerpt_column = gutter_end + leading.width();
    let caret_column = terminal_column_after(excerpt_column, &excerpt[..anchor_byte]);
    let end_column = terminal_column_after(excerpt_column, &excerpt[..highlight_end_byte]);
    let spaces = " ".repeat(caret_column - gutter_end);
    let carets = "^".repeat(end_column.saturating_sub(caret_column).max(1));
    let _ = writeln!(output, "{:gutter$} | {spaces}{carets}", "");
    output.trim_end().to_string()
}

fn terminal_column_after(start: usize, text: &str) -> usize {
    const TAB_STOP: usize = 8;
    let mut column = start;
    for (index, segment) in text.split('\t').enumerate() {
        if index > 0 {
            column += TAB_STOP - column % TAB_STOP;
        }
        column += segment.width();
    }
    column
}

pub async fn format_config_error_with_source(error: &ConfigError) -> String {
    format_config_error(error, error.source.as_deref().unwrap_or(""))
}

fn position_for_offset(contents: &str, index: usize) -> TextPosition {
    let mut index = index.min(contents.len());
    // An offset inside a UTF-8 scalar points at that scalar's start.
    while !contents.is_char_boundary(index) {
        index -= 1;
    }
    let prefix = &contents[..index];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let column = prefix.rsplit('\n').next().unwrap_or_default().chars().count();
    TextPosition {
        line: line + 1,
        column: column + 1,
    }
}

pub(crate) fn default_range() -> TextRange {
    let position = TextPosition { line: 1, column: 1 };
    TextRange {
        start: position,
        end: position,
    }
}

enum TomlNode<'a> {
    Item(&'a Item),
    Table(&'a Table),
    Value(&'a Value),
}

impl TomlNode<'_> {
    fn span(&self) -> Option<std::ops::Range<usize>> {
        match self {
            Self::Item(item) => item.span(),
            Self::Table(table) => table.span(),
            Self::Value(value) => value.span(),
        }
    }
}

fn span_for_config_error(
    contents: &str,
    path: &SerdePath,
    message: &str,
    native_span: Option<std::ops::Range<usize>>,
) -> Option<std::ops::Range<usize>> {
    let Ok(doc) = contents.parse::<Document<String>>() else {
        return native_span;
    };
    let node = node_for_path(doc.as_item(), path);
    if matches!(path.iter().last(), Some(SerdeSegment::Map { key }) if key == "features") {
        if let Some(span) = node.as_ref().and_then(|node| {
            let feature = named_feature_for_error(message)?;
            map_child(node, feature)?.span()
        }) {
            return Some(span);
        }
        // Do not guess which child of a containing table caused an error.
        return native_span.or_else(|| node?.span());
    }
    // An empty Serde path resolves to the entire document, not a better location.
    if path.iter().next().is_none() {
        return native_span;
    }
    node.and_then(|node| node.span()).or(native_span)
}

pub(crate) fn span_for_toml_key_path(
    contents: &str,
    path: &[String],
) -> Option<std::ops::Range<usize>> {
    let doc = contents.parse::<Document<String>>().ok()?;
    let mut node = TomlNode::Item(doc.as_item());
    for (index, segment) in path.iter().enumerate() {
        if index + 1 == path.len() {
            let key_span = match &node {
                TomlNode::Item(item) => item
                    .as_table_like()
                    .and_then(|table| table.get_key_value(segment))
                    .and_then(|(key, _)| key.span()),
                TomlNode::Table(table) => {
                    table.get_key_value(segment).and_then(|(key, _)| key.span())
                }
                TomlNode::Value(Value::InlineTable(table)) => {
                    table.get_key_value(segment).and_then(|(key, _)| key.span())
                }
                _ => None,
            };
            if key_span.is_some() {
                return key_span;
            }
        }

        if let Some(next) = map_child(&node, segment) {
            node = next;
            continue;
        }

        let index = segment.parse::<usize>().ok()?;
        node = seq_child(&node, index)?;
    }

    node.span()
}

fn node_for_path<'a>(item: &'a Item, path: &SerdePath) -> Option<TomlNode<'a>> {
    let segments: Vec<_> = path.iter().collect();
    let mut node = TomlNode::Item(item);
    let mut index = 0;
    while index < segments.len() {
        match &segments[index] {
            SerdeSegment::Map { key } | SerdeSegment::Enum { variant: key } => {
                if let Some(next) = map_child(&node, key) {
                    node = next;
                    index += 1;
                    continue;
                }

                if index + 1 < segments.len() {
                    index += 1;
                    continue;
                }
                return None;
            }
            SerdeSegment::Seq { index: seq_index } => {
                node = seq_child(&node, *seq_index)?;
                index += 1;
            }
            SerdeSegment::Unknown => return None,
        }
    }
    Some(node)
}

fn map_child<'a>(node: &TomlNode<'a>, key: &str) -> Option<TomlNode<'a>> {
    match node {
        TomlNode::Item(item) => {
            let table = item.as_table_like()?;
            table.get(key).map(TomlNode::Item)
        }
        TomlNode::Table(table) => table.get(key).map(TomlNode::Item),
        TomlNode::Value(Value::InlineTable(table)) => table.get(key).map(TomlNode::Value),
        _ => None,
    }
}

fn seq_child<'a>(node: &TomlNode<'a>, index: usize) -> Option<TomlNode<'a>> {
    match node {
        TomlNode::Item(Item::Value(Value::Array(array))) => array.get(index).map(TomlNode::Value),
        TomlNode::Item(Item::ArrayOfTables(array)) => array.get(index).map(TomlNode::Table),
        TomlNode::Value(Value::Array(array)) => array.get(index).map(TomlNode::Value),
        _ => None,
    }
}
