//! Helpers for mapping config parse/validation failures to file locations and
//! rendering them in a user-friendly way.

mod layer_attribution;
mod render;
mod source_location;

use self::render::bounded_error_message;
pub use self::render::format_config_error;
pub use self::render::format_config_error_with_source;
pub use codex_execpolicy::TextPosition;
pub use codex_execpolicy::TextRange;
use std::fmt;
use std::io;
use std::path::Path;
use std::path::PathBuf;
pub(crate) use layer_attribution::ConfigPathSegment;
pub(crate) use layer_attribution::config_error_for_layered_path;
pub(crate) use layer_attribution::deserialize_layered_config;
pub(crate) use source_location::default_range;
pub(crate) use source_location::span_for_toml_key_path;
pub(crate) use source_location::text_range_from_span;
use source_location::span_for_config_error;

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

pub(crate) fn io_error_from_config_error(
    error: ConfigError,
    source: Option<toml::de::Error>,
) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, ConfigLoadError::new(error, source))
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
