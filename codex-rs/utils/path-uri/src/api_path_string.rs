use crate::OpaquePath;
use crate::PathConvention;
use crate::PathUri;
use crate::is_windows_separator_byte;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use std::fmt;
use std::path::Path;
use thiserror::Error;
use ts_rs::TS;

/// A UTF-8 path for preserving raw path compatibility at the app-server API
/// boundary while Codex migrates to [`PathUri`].
///
/// Supports storing arbitrary strings read from the API and converting to and
/// from [`PathUri`] using an explicitly selected native path convention.
///
/// When converting from [`PathUri`], "native" refers to the supplied
/// [`PathConvention`], which may be foreign to the operating system running
/// this process. The inner string is private so path-producing code must use a
/// path conversion method instead of bypassing the intended conversion
/// boundary. Non-UTF-8 paths are converted to UTF-8 lossily because this API
/// value is serialized as a JSON string.
///
/// Deserialization accepts any UTF-8 string without interpreting or validating
/// it. That unrestricted construction path is intentionally available only to
/// serde: Codex-internal code cannot construct this type directly from a raw
/// `String` and is instead encouraged to convert through [`PathUri`] or
/// [`AbsolutePathBuf`]. Relative path text remains valid until an operation
/// such as [`Self::to_path_uri`] requires an absolute path.
/// The TypeScript alias describes raw wire text; use a path-to-URI conversion
/// rather than assigning it to a field that expects a file URI.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, TS)]
#[serde(transparent)]
#[ts(type = "string")]
pub struct LegacyAppPathString(String);

impl LegacyAppPathString {
    /// Preserves path text without interpreting it using the current host.
    pub fn from_path(path: &Path) -> Self {
        Self(path.to_string_lossy().into_owned())
    }

    /// Renders an absolute path using the current host's path convention.
    pub fn from_abs_path(path: &AbsolutePathBuf) -> Self {
        Self::from_path(path.as_path())
    }

    /// Renders a path URI using the requested native path convention.
    ///
    /// Rendering fails when the URI shape does not match the convention, such
    /// as a POSIX path rendered as Windows or a UNC path rendered as POSIX. It
    /// also fails when an opaque fallback does not encode an absolute path for
    /// the convention. Non-UTF-8 segments are rendered lossily, and encoded
    /// separators are emitted as native path text.
    pub fn from_path_uri(
        path: &PathUri,
        convention: PathConvention,
    ) -> Result<Self, LegacyAppPathStringError> {
        if let Some(opaque) = path.decode_opaque_path() {
            if opaque.convention() == Some(convention)
                && let Some(rendered) = render_opaque_fallback(opaque)
            {
                return Ok(Self(rendered));
            }
            return Err(LegacyAppPathStringError::OpaqueFallback {
                path: path.to_string(),
            });
        }
        render_ordinary_path(path, convention).map(Self)
    }

    /// Parses this API string as an absolute path using the requested native
    /// path convention and returns its canonical path URI.
    pub fn to_path_uri(
        &self,
        convention: PathConvention,
    ) -> Result<PathUri, LegacyAppPathStringError> {
        PathUri::from_absolute_native_path(&self.0, convention).ok_or_else(|| {
            LegacyAppPathStringError::InvalidNativePath {
                path: self.0.clone(),
                convention: Some(convention),
            }
        })
    }

    /// Parses this API string as an absolute path using the convention inferred from its spelling.
    pub fn to_inferred_path_uri(&self) -> Option<PathUri> {
        self.to_path_uri(self.infer_absolute_path_convention()?)
            .ok()
    }

    /// Renders this API path for display in a user interface.
    ///
    /// Absolute paths are normalized using their inferred native convention.
    /// Strings that cannot be interpreted as absolute paths retain their raw
    /// API spelling.
    pub fn render_for_ui(&self) -> String {
        self.infer_absolute_path_convention()
            .and_then(|convention| {
                let path = self.to_path_uri(convention).ok()?;
                Self::from_path_uri(&path, convention).ok()
            })
            .map(Self::into_string)
            .unwrap_or_else(|| self.0.clone())
    }

    /// Parses this API string as a host-native absolute path.
    pub fn to_inferred_abs_path(&self) -> Option<AbsolutePathBuf> {
        AbsolutePathBuf::from_absolute_path_checked(self.as_str()).ok()
    }

    /// Infers the path convention of an absolute API path from its spelling.
    ///
    /// Relative paths and ambiguous spellings return `None`. In particular,
    /// slash-prefixed paths are treated as POSIX even when they could also be
    /// interpreted as slash-delimited Windows UNC paths.
    pub fn infer_absolute_path_convention(&self) -> Option<PathConvention> {
        let bytes = self.0.as_bytes();
        let has_windows_drive_root = matches!(
            bytes,
            [drive, b':', separator, ..]
                if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
        );
        if has_windows_drive_root || self.0.starts_with(r"\\") {
            Some(PathConvention::Windows)
        } else if self.0.starts_with('/') {
            Some(PathConvention::Posix)
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<AbsolutePathBuf> for LegacyAppPathString {
    fn from(path: AbsolutePathBuf) -> Self {
        Self::from_abs_path(&path)
    }
}

impl From<PathUri> for LegacyAppPathString {
    fn from(path: PathUri) -> Self {
        Self(path.inferred_native_path_string())
    }
}

impl TryFrom<LegacyAppPathString> for PathUri {
    type Error = LegacyAppPathStringError;

    fn try_from(path: LegacyAppPathString) -> Result<Self, Self::Error> {
        let Some(convention) = path.infer_absolute_path_convention() else {
            return Err(LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: None,
            });
        };
        PathUri::from_absolute_native_path(path.as_str(), convention).ok_or({
            LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: Some(convention),
            }
        })
    }
}

impl TryFrom<LegacyAppPathString> for AbsolutePathBuf {
    type Error = LegacyAppPathStringError;

    fn try_from(path: LegacyAppPathString) -> Result<Self, Self::Error> {
        AbsolutePathBuf::from_absolute_path_checked(path.as_str()).map_err(|_| {
            LegacyAppPathStringError::InvalidNativePath {
                path: path.0,
                convention: None,
            }
        })
    }
}

pub(super) fn render_inferred_path(path: &PathUri) -> Option<String> {
    match path.decode_opaque_path() {
        Some(opaque) => render_opaque_fallback(opaque),
        None => render_ordinary_path(path, path.ordinary_path_convention()).ok(),
    }
}

fn render_opaque_fallback(path: OpaquePath) -> Option<String> {
    match path {
        OpaquePath::Posix(bytes) => Some(
            String::from_utf8(bytes)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
        ),
        OpaquePath::Windows(wide) => Some(String::from_utf16_lossy(&wide)),
        OpaquePath::Unknown => None,
    }
}

fn render_ordinary_path(
    path: &PathUri,
    convention: PathConvention,
) -> Result<String, LegacyAppPathStringError> {
    match convention {
        PathConvention::Posix => render_posix_path(path),
        PathConvention::Windows => render_windows_path(path),
    }
}

impl fmt::Display for LegacyAppPathString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for LegacyAppPathString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl JsonSchema for LegacyAppPathString {
    fn schema_name() -> String {
        "LegacyAppPathString".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

fn render_posix_path(path: &PathUri) -> Result<String, LegacyAppPathStringError> {
    let url = &path.0;
    // POSIX file paths do not have a UNC authority, so `file://server/share`
    // cannot be represented as `/share` without losing the server identity.
    if url.host_str().is_some() {
        return Err(incompatible_convention(path, PathConvention::Posix));
    }

    // URI segments are already separated with `/` on every host. Decode each
    // one independently so `file:///a%20dir/file` becomes `/a dir/file`.
    let mut rendered = String::with_capacity(url.path().len());
    for segment in path_segments(url) {
        rendered.push('/');
        append_native_segment(&mut rendered, segment);
    }
    Ok(rendered)
}

fn render_windows_path(path: &PathUri) -> Result<String, LegacyAppPathStringError> {
    let url = &path.0;
    let host = url.host_str();
    let mut segments = path_segments(url);
    let mut rendered = String::with_capacity(url.path().len() + host.map_or(0, |host| host.len() + 2));
    if let Some(host) = host {
        // A URI authority selects the UNC form: `file://server/share/file`
        // becomes `\\server\share\file`. The first segment is the share name,
        // which must be present.
        let Some(share) = segments.next() else {
            return Err(incompatible_convention(path, PathConvention::Windows));
        };
        if share.is_empty() {
            return Err(incompatible_convention(path, PathConvention::Windows));
        }
        rendered.push_str(r"\\");
        rendered.push_str(host);
        rendered.push('\\');
        append_native_segment(&mut rendered, share);
    } else {
        // Without an authority, Windows requires a drive root. For example,
        // `file:///C:/src/main.rs` begins with the `C:` URI segment and renders
        // as `C:\src\main.rs`; a POSIX URI such as `file:///usr/bin` is rejected.
        let Some(drive) = segments.next() else {
            return Err(incompatible_convention(path, PathConvention::Windows));
        };
        let drive = urlencoding::decode_binary(drive.as_bytes());
        let [letter, b':'] = drive.as_ref() else {
            return Err(incompatible_convention(path, PathConvention::Windows));
        };
        if !letter.is_ascii_alphabetic() {
            return Err(incompatible_convention(path, PathConvention::Windows));
        }
        rendered.push(char::from(*letter));
        rendered.push(':');
    }

    for segment in segments {
        // URL path separators become Windows separators after each component
        // has been decoded.
        rendered.push('\\');
        append_native_segment(&mut rendered, segment);
    }
    // `file:///C:` and `file:///C:/` both identify the drive root, never the
    // drive-relative path `C:`.
    if rendered.len() == 2 && rendered.as_bytes()[1] == b':' {
        rendered.push('\\');
    }
    Ok(rendered)
}

fn path_segments(url: &url::Url) -> std::str::Split<'_, char> {
    url.path_segments()
        .unwrap_or_else(|| unreachable!("validated file URLs have path segments"))
}

fn append_native_segment(rendered: &mut String, segment: &str) {
    // Decode exactly once. Thus `%252F` renders as the literal text `%2F`.
    // Append valid UTF-8 directly and substitute each invalid byte sequence
    // in place, without allocating a temporary lossy string.
    let bytes = urlencoding::decode_binary(segment.as_bytes());
    for chunk in bytes.utf8_chunks() {
        rendered.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            rendered.push(char::REPLACEMENT_CHARACTER);
        }
    }
}

fn incompatible_convention(path: &PathUri, convention: PathConvention) -> LegacyAppPathStringError {
    LegacyAppPathStringError::IncompatibleConvention {
        path: path.to_string(),
        convention,
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LegacyAppPathStringError {
    #[error("opaque fallback path URI `{path}` cannot be recovered as a native path")]
    OpaqueFallback { path: String },
    #[error("path URI `{path}` cannot be rendered using {convention} path syntax")]
    IncompatibleConvention {
        path: String,
        convention: PathConvention,
    },
    #[error(
        "path `{path}` is not absolute{convention}",
        convention = .convention.map(|convention| format!(" using {convention} path syntax")).unwrap_or_default()
    )]
    InvalidNativePath {
        path: String,
        convention: Option<PathConvention>,
    },
}

