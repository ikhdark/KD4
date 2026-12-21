//! Typed, immutable `file:` URIs with cross-platform path inspection.
//!
//! See [`PathUri`] for scheme, normalization, and serialization behavior.

use base64::Engine;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use thiserror::Error;
use ts_rs::TS;
use url::Url;

mod absolute_path_normalization;
mod api_path_string;
mod containment;
mod native;

use absolute_path_normalization::path_uri_from_segments;
use absolute_path_normalization::push_native_segment;
use native::parse_posix_path;

pub use api_path_string::LegacyAppPathString;
pub use api_path_string::LegacyAppPathStringError;

pub const FILE_SCHEME: &str = "file";
const BAD_PATH_URI_PREFIX: &str = "file:///%00/bad/path/";
// A slash-leading UTF-16 payload is otherwise indistinguishable from POSIX bytes.
const WINDOWS_BAD_PATH_URI_PREFIX: &str = "file:///%00/bad/path/windows/";

/// An immutable, cross-platform representation of a `file:` URI.
///
/// Only the `file:` scheme is currently accepted. Construction validates the
/// URL, and the URI cannot be mutated after construction. [`Self::basename`],
/// [`Self::parent`], and [`Self::join`] operate on URI path segments without
/// interpreting them using the operating system running Codex. Fallback URIs
/// created by [`Self::from_abs_path`] are opaque except for validated ordinary
/// Windows UNC paths (whose hierarchy stops at the share root) and normalized
/// UTF-8 POSIX paths whose first component could be mistaken for a drive.
///
/// `file:` paths retain their URI spelling so they can be parsed independently
/// of the current host. A local POSIX `file:` URI can also retain
/// percent-encoded non-UTF-8 bytes for lossless native round trips.
///
/// Like [VS Code resources], path operations use `/` URI separators on every
/// host. Lexical operations infer a POSIX or Windows convention from URI spelling
/// and preserve drive or UNC share roots when traversing parents or joining paths.
/// This interpretation is independent of the host operating system. These operations
/// do not consult the host filesystem or resolve aliases, symlinks, case sensitivity,
/// or Unicode normalization.
///
/// Serde represents a `PathUri` as its canonical URI string. Deserialization
/// accepts only valid `file:` URI strings. These strings round-trip through
/// their canonical URL form, including encoded non-UTF-8 path bytes.
/// The generated TypeScript alias describes the wire string, not a validated
/// URI. A native path is not a file URI; convert or validate before sending.
///
/// [VS Code resources]: https://github.com/microsoft/vscode/blob/main/src/vs/base/common/resources.ts
#[derive(Clone, Debug, PartialEq, Eq, Hash, TS)]
#[ts(type = "string")]
pub struct PathUri(Url);

impl PathUri {
    /// The serialized URI, without allocating a display string.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Parses and validates a `file:` URI.
    pub fn parse(uri: &str) -> Result<Self, PathUriParseError> {
        Url::parse(uri)?.try_into()
    }

    fn from_opaque_path_bytes(path_bytes: &[u8]) -> Self {
        Self::encode_opaque_path(BAD_PATH_URI_PREFIX, path_bytes)
    }

    fn from_windows_opaque_path_bytes(path_bytes: &[u8]) -> Self {
        let prefix = if path_bytes.starts_with(&[b'/', 0]) {
            WINDOWS_BAD_PATH_URI_PREFIX
        } else {
            BAD_PATH_URI_PREFIX
        };
        Self::encode_opaque_path(prefix, path_bytes)
    }

    fn encode_opaque_path(prefix: &str, path_bytes: &[u8]) -> Self {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path_bytes);
        let Ok(url) = Url::parse(&format!("{prefix}{encoded}")) else {
            unreachable!("URL-safe base64 produces a valid fallback URI");
        };
        // The internal producer supplies an absolute path, so the encoded
        // segment is nonempty and needs no round-trip validation.
        Self(url)
    }

    /// Returns the percent-encoded URI path.
    ///
    /// The URL authority is not included. For example,
    /// `file://server/share/file.rs` has the path `/share/file.rs`.
    pub fn encoded_path(&self) -> &str {
        self.0.path()
    }

    fn decode_opaque_path(&self) -> Option<OpaquePath> {
        let bytes = decode_bad_path_uri(&self.0)?;
        if !self.as_str().starts_with(WINDOWS_BAD_PATH_URI_PREFIX) && bytes.starts_with(b"/") {
            return Some(OpaquePath::Posix(bytes));
        }
        Some(windows_path_units(&bytes).map_or(OpaquePath::Unknown, OpaquePath::Windows))
    }

    fn preserve_posix_join(self, pipe_drive: bool) -> Self {
        if !pipe_drive && self.ordinary_path_convention() == PathConvention::Posix {
            return self;
        }

        let mut native = urlencoding::decode_binary(self.encoded_path().as_bytes()).into_owned();
        if pipe_drive {
            // The URL setter normalizes a leading `C|` to `C:`. Restore the
            // native spelling before storing it as an opaque POSIX path.
            native[2] = b'|';
        }
        Self::from_opaque_path_bytes(&native)
    }

    /// Infers the native path convention represented by this URI.
    ///
    /// A URI authority is treated as a Windows UNC host, and a leading
    /// drive-letter segment such as `C:` is treated as a Windows drive. All
    /// other ordinary file URIs are treated as POSIX paths. This deliberately
    /// classifies `file:///C:/src` as Windows even though `/C:/src` is also a
    /// valid POSIX path. In practice, POSIX paths with a drive-shaped first
    /// component are rare enough that recognizing foreign Windows paths is the
    /// more useful default.
    ///
    /// Opaque fallback URIs are inspected for an absolute POSIX byte prefix or
    /// an absolute Windows UTF-16LE prefix. `None` is returned when their
    /// payload does not identify either convention.
    ///
    /// TODO(anp): Once `PathUri` carries an environment identifier, prefer the
    /// environment's declared convention over this spelling-based heuristic.
    pub fn infer_path_convention(&self) -> Option<PathConvention> {
        match self.decode_opaque_path() {
            Some(path) => path.convention(),
            None => Some(self.ordinary_path_convention()),
        }
    }

    fn first_segment_drive_letter(&self) -> Option<u8> {
        self.0
            .path_segments()?
            .find(|segment| !segment.is_empty())
            .and_then(windows_drive_uri_letter)
    }

    fn ordinary_path_convention(&self) -> PathConvention {
        if self.0.host_str().is_some() || self.first_segment_drive_letter().is_some() {
            PathConvention::Windows
        } else {
            PathConvention::Posix
        }
    }

    /// Renders this URI using the native path syntax inferred from its shape.
    ///
    /// This is independent of the current host: a Windows URI renders with
    /// Windows separators on every host. If the convention cannot be inferred
    /// or the URI cannot be represented using that convention, the canonical
    /// URI string is returned instead.
    pub fn inferred_native_path_string(&self) -> String {
        api_path_string::render_inferred_path(self).unwrap_or_else(|| self.to_string())
    }

    /// Returns the decoded final URI path segment, or `None` for the URI root
    /// or an opaque fallback without validated native hierarchy.
    ///
    /// If the segment contains non-UTF-8 encoded bytes, its percent-encoded
    /// spelling is returned instead.
    pub fn basename(&self) -> Option<String> {
        if let Some(path) = self.decode_opaque_path() {
            if let Some(path) = path.posix_drive_path() {
                return path.rsplit_once('/').map(|(_, name)| name.to_owned());
            }
            let mut parts = path.unc_components()?;
            parts.clone().nth(2)?;
            return String::from_utf16(parts.next_back()?).ok();
        }

        self.0
            .path_segments()?
            .rfind(|segment| !segment.is_empty())
            .map(decode_uri_path)
    }

    /// Renders this URI as a path-flavored string using its inferred convention.
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.inferred_native_path_string())
    }

    /// Returns the lexical parent without crossing the inferred native path root.
    ///
    /// POSIX `/`, Windows drive roots, Windows UNC share roots, and opaque fallback
    /// URIs without validated native hierarchy have no parent.
    pub fn parent(&self) -> Option<Self> {
        if let Some(path) = self.decode_opaque_path() {
            if let Some(path) = path.posix_drive_path() {
                let (parent, _) = path.rsplit_once('/')?;
                return parse_posix_path(if parent.is_empty() { "/" } else { parent });
            }
            let mut parts = path.unc_components()?;
            parts.clone().nth(2)?;
            parts.next_back();
            return Some(Self::from_unc_components(parts));
        }

        let convention = self.ordinary_path_convention();
        // In URI form, both a Windows drive root (`file:///C:`) and a UNC share root
        // (`file://server/share`) retain one non-empty path segment. Keep that segment as the
        // anchor so parent traversal cannot produce a URI that is not an absolute Windows path.
        let anchor_depth = usize::from(convention == PathConvention::Windows);
        let depth = self
            .0
            .path_segments()?
            .filter(|segment| !segment.is_empty())
            .take(anchor_depth + 1)
            .count();
        if depth <= anchor_depth {
            return None;
        }
        let mut url = self.0.clone();
        let parent = self.0.path().trim_end_matches('/').rsplit_once('/')?.0;
        url.set_path(parent.trim_end_matches('/'));
        Some(Self(url))
    }

    /// Returns this URI and each lexical parent up to its inferred native path root.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), Self::parent)
    }

    /// Lexically resolves native absolute or relative path text against this URI.
    ///
    /// Path text is interpreted using the POSIX or Windows convention inferred
    /// from the base URI. An absolute path replaces the base URI's path, while a
    /// relative path is appended lexically. Windows root-relative paths retain
    /// the base drive or UNC share. Same-drive relative paths use the base;
    /// other-drive relative paths and UNC prefixes without a share are rejected.
    /// Empty and `.` segments are ignored, while `..` removes one segment
    /// without escaping the POSIX root, Windows drive, or UNC share. Literal
    /// `%`, `?`, and `#` characters are percent-encoded as filename text. Paths
    /// containing a null character are rejected because they cannot be safely
    /// converted to native paths.
    /// Opaque fallback URIs reject relative joins unless they encode validated
    /// native hierarchy. Absolute paths can replace an inferred base.
    pub fn join(&self, path: &str) -> Result<Self, PathUriParseError> {
        if path.contains('\0') {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: path.to_string(),
            });
        }
        if path.is_empty() {
            return Ok(self.clone());
        }
        let opaque = self.decode_opaque_path();
        let convention = match &opaque {
            Some(path) => path.convention().ok_or_else(|| PathUriParseError::InvalidFileUriPath {
                path: self.to_string(),
            })?,
            None => self.ordinary_path_convention(),
        };
        // An absolute native path is already fully resolved, so replace the base URI's main path
        // instead of appending it.
        if let Some(absolute) = Self::from_absolute_native_path(path, convention) {
            return Ok(absolute);
        }
        let path_bytes = path.as_bytes();
        let path = if convention == PathConvention::Windows
            && matches!(path_bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
        {
            let same_drive = self
                .first_segment_drive_letter()
                .is_some_and(|drive| drive.eq_ignore_ascii_case(&path_bytes[0]));
            if !same_drive {
                return Err(PathUriParseError::InvalidFileUriPath {
                    path: path.to_string(),
                });
            }
            &path[2..]
        } else {
            path
        };
        if path.is_empty() {
            return Ok(self.clone());
        }
        let path_bytes = path.as_bytes();
        // A UNC prefix without a share, such as `\\server`, is not relative to the base either.
        if convention == PathConvention::Windows
            && matches!(path_bytes, [first, second, ..]
                if is_windows_separator_byte(*first) && is_windows_separator_byte(*second))
        {
            return Err(PathUriParseError::InvalidFileUriPath {
                path: path.to_string(),
            });
        }
        if let Some(opaque) = opaque {
            if let Some(parts) = opaque.posix_drive_components() {
                return path_uri_from_segments(
                    PathConvention::Posix,
                    /*host*/ None,
                    parts.chain(path.split('/').filter(|part| !part.is_empty())),
                )
                .ok_or_else(|| PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                });
            }
            let Some(parts) = opaque.unc_components() else {
                return Err(PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                });
            };
            let mut parts = parts.map(Cow::Borrowed).collect::<Vec<_>>();
            if path.starts_with(is_windows_separator_char) {
                parts.truncate(2);
            }
            for part in path.split(is_windows_separator_char) {
                match part {
                    "" | "." => {}
                    ".." => {
                        if parts.len() > 2 {
                            parts.pop();
                        }
                    }
                    part => parts.push(Cow::Owned(part.encode_utf16().collect())),
                }
            }
            return Ok(Self::from_unc_components(parts.iter().map(Cow::as_ref)));
        }

        let anchor_depth = usize::from(convention == PathConvention::Windows);
        let windows_root_relative = convention == PathConvention::Windows
            && matches!(path_bytes, [b'\\' | b'/', ..]);
        let inherited = if windows_root_relative { anchor_depth } else { usize::MAX };
        let mut encoded = String::with_capacity(self.encoded_path().len().saturating_add(path.len()));
        let mut starts = Vec::new();
        for segment in self.encoded_path().split('/').filter(|part| !part.is_empty()).take(inherited) {
            starts.push(encoded.len());
            encoded.push('/');
            encoded.push_str(segment);
        }
        for component in convention.path_segments(path) {
            match component {
                "" | "." => {}
                ".." => {
                    if starts.len() > anchor_depth && let Some(start) = starts.pop() {
                        encoded.truncate(start);
                    }
                }
                component => {
                    starts.push(encoded.len());
                    push_native_segment(&mut encoded, component);
                }
            }
        }
        let pipe_drive = convention == PathConvention::Posix
            && encoded.as_bytes().get(1..starts.get(1).copied().unwrap_or(encoded.len()))
                .is_some_and(|first| is_posix_drive_like(first) && first.ends_with(b"|"));
        let mut url = self.0.clone();
        url.set_path(if encoded.is_empty() { "/" } else { &encoded });
        let uri = Self::try_from(url)?;
        Ok(if convention == PathConvention::Posix {
            uri.preserve_posix_join(pipe_drive)
        } else {
            uri
        })
    }

    /// Returns a clone of the canonical URL.
    pub fn to_url(&self) -> Url {
        self.0.clone()
    }
}

impl TryFrom<Url> for PathUri {
    type Error = PathUriParseError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        if url.scheme() != FILE_SCHEME {
            return Err(PathUriParseError::UnsupportedScheme(
                url.scheme().to_string(),
            ));
        }
        validate_file_url(&url)?;
        let url = without_localhost_authority(url);
        Ok(Self(url))
    }
}

impl TryFrom<String> for PathUri {
    type Error = PathUriParseError;

    fn try_from(uri: String) -> Result<Self, Self::Error> {
        Self::parse(&uri)
    }
}

impl<'de> Deserialize<'de> for PathUri {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl FromStr for PathUri {
    type Err = PathUriParseError;

    fn from_str(uri: &str) -> Result<Self, Self::Err> {
        Self::parse(uri)
    }
}

impl fmt::Display for PathUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for PathUri {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.0.as_str())
    }
}

impl JsonSchema for PathUri {
    fn schema_name() -> String {
        "PathUri".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

/// Removes the local `localhost` alias while retaining non-local UNC authority.
fn without_localhost_authority(mut url: Url) -> Url {
    if url.host_str() == Some("localhost") {
        let Ok(()) = url.set_host(None) else {
            unreachable!("validated file URLs can remove a localhost authority");
        };
    }
    url
}

/// Percent-decodes a URI path when it is valid UTF-8.
///
/// `file:` URLs may contain encoded non-UTF-8 bytes. In that case the encoded
/// spelling remains available for lexical inspection while the original `Url`
/// is retained for lossless native conversion.
fn decode_uri_path(path: &str) -> String {
    urlencoding::decode(path)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_else(|_| path.to_string())
}

/// Returns the original platform path bytes from a canonical bad-path URI.
fn decode_bad_path_uri(url: &Url) -> Option<Vec<u8>> {
    let encoded_path = url
        .as_str()
        .strip_prefix(WINDOWS_BAD_PATH_URI_PREFIX)
        .or_else(|| url.as_str().strip_prefix(BAD_PATH_URI_PREFIX))?;
    if encoded_path.is_empty() || encoded_path.contains('/') {
        return None;
    }

    // This engine rejects padding, non-alphabet bytes, and nonzero trailing bits,
    // so a successful decode already proves the canonical unpadded spelling.
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded_path)
        .ok()
}

fn windows_drive_uri_letter(segment: &str) -> Option<u8> {
    match urlencoding::decode_binary(segment.as_bytes()).as_ref() {
        [drive, b':'] if drive.is_ascii_alphabetic() => Some(*drive),
        _ => None,
    }
}

fn has_windows_drive_root(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        [drive, b':', separator, ..]
            if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
    )
}

enum OpaquePath {
    Posix(Vec<u8>),
    Windows(Vec<u16>),
    Unknown,
}

impl OpaquePath {
    fn convention(&self) -> Option<PathConvention> {
        match self {
            Self::Posix(_) => Some(PathConvention::Posix),
            Self::Windows(_) => Some(PathConvention::Windows),
            Self::Unknown => None,
        }
    }

    // Only the checked UTF-8 representation used to disambiguate a first
    // drive-like component has POSIX hierarchy. Other POSIX fallbacks retain
    // opaque identity without interpreting invalid or exceptional path bytes.
    fn posix_drive_path(&self) -> Option<&str> {
        let Self::Posix(bytes) = self else {
            return None;
        };
        let path = std::str::from_utf8(bytes).ok()?;
        let mut parts = path.strip_prefix('/')?.split('/');
        let first = parts.next()?;
        if !is_posix_drive_like(first.as_bytes())
            || parts.any(|part| part.is_empty() || matches!(part, "." | "..") || part.contains('\0'))
        {
            return None;
        }
        Some(path)
    }

    fn posix_drive_components(&self) -> Option<std::str::Split<'_, char>> {
        Some(self.posix_drive_path()?.strip_prefix('/')?.split('/'))
    }

    // Only ordinary, normalized UNC grammar has hierarchy. Namespace paths
    // and malformed payloads remain opaque, with no lossy text conversion.
    fn unc_components(&self) -> Option<impl DoubleEndedIterator<Item = &[u16]> + Clone> {
        let Self::Windows(wide) = self else {
            return None;
        };
        let [first, second, tail @ ..] = wide.as_slice() else {
            return None;
        };
        if !is_windows_separator_unit(*first) || !is_windows_separator_unit(*second) {
            return None;
        }
        let split = tail.split(|c| is_windows_separator_unit(*c));
        let mut prefix = split.clone();
        let host = prefix.next().filter(|part| !part.is_empty())?;
        prefix.next().filter(|part| !part.is_empty())?;
        if host == [63] || split.clone().any(|part| part == [46] || part == [46, 46]) {
            return None;
        }
        Some(split.filter(|part| !part.is_empty()))
    }
}

fn is_windows_separator_unit(unit: u16) -> bool {
    unit == 92 || unit == 47
}

fn windows_path_units(bytes: &[u8]) -> Option<Vec<u16>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let wide = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    (!wide.contains(&0) && is_absolute_windows_path(&wide)).then_some(wide)
}

fn is_absolute_windows_path(wide: &[u16]) -> bool {
    if matches!(wide, [drive, 58, separator, ..]
        if u8::try_from(*drive).is_ok_and(|c| c.is_ascii_alphabetic())
            && is_windows_separator_unit(*separator))
    {
        return true;
    }
    let [first, second, tail @ ..] = wide else {
        return false;
    };
    if !is_windows_separator_unit(*first) || !is_windows_separator_unit(*second) {
        return false;
    }

    let mut parts = tail.split(|c| is_windows_separator_unit(*c));
    fn valid_root_component(part: Option<&[u16]>) -> bool {
        part.is_some_and(|part| !matches!(part, [] | [46] | [46, 46]))
    }

    match parts.next() {
        Some([46] | [63]) => {
            // Device and verbatim paths have their own anchors, not an
            // ordinary UNC server/share pair.
            let target = parts.next();
            if tail.first() == Some(&63)
                && target.is_some_and(|part| {
                    part.len() == 3
                        && part.iter().zip(b"UNC").all(|(&unit, byte)| {
                            u8::try_from(unit).is_ok_and(|unit| unit.eq_ignore_ascii_case(byte))
                        })
                })
            {
                return valid_root_component(parts.next()) && valid_root_component(parts.next());
            }
            if tail.first() == Some(&63)
                && matches!(target, Some([drive, 58])
                    if u8::try_from(*drive).is_ok_and(|c| c.is_ascii_alphabetic()))
            {
                return parts.next().is_some();
            }
            valid_root_component(target)
        }
        host => valid_root_component(host) && valid_root_component(parts.next()),
    }
}

fn is_posix_drive_like(bytes: &[u8]) -> bool {
    matches!(bytes, [drive, b':' | b'|'] if drive.is_ascii_alphabetic())
}

fn is_windows_separator_char(character: char) -> bool {
    matches!(character, '\\' | '/')
}

pub(crate) fn is_windows_separator_byte(character: u8) -> bool {
    matches!(character, b'\\' | b'/')
}

/// Rejects URI metadata that has no defined meaning for `file:` URIs.
fn validate_common_known_uri(url: &Url) -> Result<(), PathUriParseError> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PathUriParseError::CredentialsNotAllowed);
    }
    if url.port().is_some() {
        return Err(PathUriParseError::PortNotAllowed);
    }
    if url.query().is_some() {
        return Err(PathUriParseError::QueryNotAllowed);
    }
    if url.fragment().is_some() {
        return Err(PathUriParseError::FragmentNotAllowed);
    }
    Ok(())
}

/// Applies the common URI checks plus `file:` path-byte restrictions.
fn validate_file_url(url: &Url) -> Result<(), PathUriParseError> {
    validate_common_known_uri(url)?;
    // `Url` accepts `%00`, but native path APIs use null as a terminator and
    // `Url::to_file_path` cannot represent a decoded null byte.
    if urlencoding::decode_binary(url.path().as_bytes()).contains(&0)
        && decode_bad_path_uri(url).is_none()
    {
        return Err(PathUriParseError::InvalidFileUriPath {
            path: url.to_string(),
        });
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathUriParseError {
    #[error("invalid URI: {0}")]
    InvalidUri(#[from] url::ParseError),
    #[error("unsupported path URI scheme `{0}`")]
    UnsupportedScheme(String),
    #[error("'{path}' is invalid on '{os}'", os = std::env::consts::OS)]
    InvalidFileUriPath { path: String },
    #[error("credentials are not allowed in path URIs")]
    CredentialsNotAllowed,
    #[error("ports are not allowed in path URIs")]
    PortNotAllowed,
    #[error("query parameters are not allowed in path URIs")]
    QueryNotAllowed,
    #[error("fragments are not allowed in path URIs")]
    FragmentNotAllowed,
}

/// Path syntax used to render a [`PathUri`] as an operating-system path.
///
/// This describes path grammar rather than a specific operating system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum PathConvention {
    Posix,
    Windows,
}

impl PathConvention {
    /// Returns the path convention used by the current process.
    pub const fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Posix
        }
    }

    /// Splits absolute or relative native path text into lexical segments.
    ///
    /// This does not validate the path or require it to be absolute. POSIX paths split on `/`,
    /// while Windows paths split on both `\\` and `/`. Empty segments are retained.
    pub fn path_segments(self, path: &str) -> impl DoubleEndedIterator<Item = &str> {
        path.split(move |character| match self {
            Self::Posix => character == '/',
            Self::Windows => is_windows_separator_char(character),
        })
    }
}

impl fmt::Display for PathConvention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Posix => f.write_str("POSIX"),
            Self::Windows => f.write_str("Windows"),
        }
    }
}

