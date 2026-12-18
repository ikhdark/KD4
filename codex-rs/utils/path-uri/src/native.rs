use codex_utils_absolute_path::AbsolutePathBuf;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use url::Url;

use super::OpaquePath;
use super::PathConvention;
use super::PathUri;
use super::PathUriParseError;
use super::absolute_path_normalization::path_uri_from_segments;
use super::decode_uri_path;
use super::is_posix_drive_like;
use super::is_windows_drive_uri_segment;
use super::is_windows_separator_byte;
use super::is_windows_separator_char;

impl PathUri {
    /// Converts an absolute path on the current host to a `file:` URI.
    ///
    /// Paths without a valid URI representation are replaced by
    /// `file:///%00/bad/path/<base64>`, where `<base64>` is the URL-safe, unpadded
    /// encoding of the original path (Unix bytes or Windows UTF-16LE). This
    /// uses `file:///%00/bad/path/windows/<base64>` for slash-leading Windows
    /// payloads, so legacy POSIX bytes cannot be mistaken for UTF-16 paths.
    /// Fallbacks include paths containing nulls and, on Windows, unsupported prefix
    /// kinds such as device and generic verbatim namespaces, non-Unicode path
    /// or UNC components, and UNC server names that are not valid URL hosts.
    /// The encoded null reserves a URI namespace that cannot collide with a
    /// real path on Unix or Windows.
    pub fn from_abs_path(path: &AbsolutePathBuf) -> Self {
        // Checked native normalization already simplifies safe extended aliases.
        // A surviving namespace prefix is significant even when `url` accepts it.
        let namespace = matches!(path.as_path().components().next(),
            Some(std::path::Component::Prefix(prefix))
                if !matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::UNC(_, _)));
        let localhost_unc = matches!(path.as_path().components().next(),
            Some(std::path::Component::Prefix(prefix))
                if matches!(prefix.kind(), std::path::Prefix::UNC(host, _) | std::path::Prefix::VerbatimUNC(host, _)
                    if host.to_str().is_some_and(|host| host.eq_ignore_ascii_case("localhost"))));
        let posix_drive_like = PathConvention::native() == PathConvention::Posix
            && path.as_path().components().nth(1).is_some_and(|component| {
                is_posix_drive_like(component.as_os_str().as_encoded_bytes())
            });
        if !namespace
            && !localhost_unc
            && !posix_drive_like
            && !path.as_path().as_os_str().as_encoded_bytes().contains(&0)
            && let Ok(url) = Url::from_file_path(path.as_path())
            && let Ok(uri) = Self::try_from(url)
            && uri.ordinary_path_convention() == PathConvention::native()
        {
            return uri;
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self::from_opaque_path_bytes(path.as_path().as_os_str().as_bytes())
        }
        #[cfg(windows)]
        {
            let path_bytes = {
                use std::os::windows::ffi::OsStrExt;
                path.as_path()
                    .as_os_str()
                    .encode_wide()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            };
            Self::from_windows_opaque_path_bytes(&path_bytes)
        }
    }

    /// Parses an absolute native path using the specified path convention.
    pub(crate) fn from_absolute_native_path(
        path: &str,
        convention: PathConvention,
    ) -> Option<Self> {
        match convention {
            PathConvention::Posix => parse_posix_path(path),
            PathConvention::Windows => parse_windows_path(path),
        }
    }

    pub(super) fn from_unc_components<'a>(parts: impl IntoIterator<Item = &'a [u16]>) -> Self {
        let mut wide = vec![92, 92];
        for (index, part) in parts.into_iter().enumerate() {
            if index != 0 {
                wide.push(92);
            }
            wide.extend_from_slice(part);
        }
        // An opaque child can have an ordinary, representable parent. Reuse
        // native producer eligibility instead of forging an opaque spelling.
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let path = PathBuf::from(std::ffi::OsString::from_wide(&wide));
            let Ok(uri) = Self::from_host_native_path(path) else {
                unreachable!("validated ordinary UNC components form an absolute path");
            };
            uri
        }
        #[cfg(not(windows))]
        {
            if let Ok(path) = String::from_utf16(&wide)
                && let Some(uri) = parse_windows_path(&path)
            {
                return uri;
            }
            Self::from_windows_opaque_path_bytes(
                &wide
                    .into_iter()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            )
        }
    }

    /// Converts a path on the current host to a `file:` URI.
    ///
    /// Relative paths are reported as invalid input. Absolute paths without a
    /// valid URI representation use the fallback documented on
    /// [`Self::from_abs_path`].
    pub fn from_host_native_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = AbsolutePathBuf::from_absolute_path_checked(path)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        Ok(Self::from_abs_path(&path))
    }

    /// Converts this file URI to a path using the current host's path rules.
    ///
    /// The URI's inferred path convention must match the current host. Conversion should succeed
    /// when the URI was created from an [`AbsolutePathBuf`] on the current host, including fallback
    /// URIs created by [`Self::from_abs_path`]. Foreign conventions are rejected rather than being
    /// projected onto a syntactically valid but unrelated host path.
    pub fn to_abs_path(&self) -> io::Result<AbsolutePathBuf> {
        let opaque = self.decode_opaque_path();
        let convention = match &opaque {
            Some(path) => path.convention(),
            None => Some(self.ordinary_path_convention()),
        };
        if convention != Some(PathConvention::native()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }
        if let Some(opaque) = opaque {
            #[cfg(unix)]
            let decoded_path = match opaque {
                OpaquePath::Posix(bytes) => {
                    use std::os::unix::ffi::OsStringExt;
                    PathBuf::from(std::ffi::OsString::from_vec(bytes))
                }
                _ => unreachable!("host convention was checked"),
            };
            #[cfg(windows)]
            let decoded_path = match opaque {
                OpaquePath::Windows(wide) => {
                    use std::os::windows::ffi::OsStringExt;
                    PathBuf::from(std::ffi::OsString::from_wide(&wide))
                }
                _ => unreachable!("host convention was checked"),
            };
            if let Ok(path) = AbsolutePathBuf::from_absolute_path_checked(&decoded_path)
                && (Self::from_abs_path(&path).eq(self)
                    // Legacy safe extended aliases were emitted opaquely. Accept
                    // only the checked, safely simplified namespace form.
                    || path.as_path() != decoded_path.as_path()
                        && codex_utils_absolute_path::normalize_for_native_workdir(&decoded_path)
                            == path.as_path())
            {
                return Ok(path);
            }

            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            ));
        }

        // The URL adapter accepts only some escaped drive spellings. Normalize the drive in a
        // temporary URL, leaving this URI's serialized identity and all other escapes intact.
        let mut url = std::borrow::Cow::Borrowed(&self.0);
        if self.0.host_str().is_none()
            && let Some(drive) = self
                .0
                .path_segments()
                .and_then(|mut segments| segments.next())
            && drive.contains('%')
            && is_windows_drive_uri_segment(drive)
        {
            let path = format!(
                "/{}{}",
                decode_uri_path(drive),
                &self.0.path()[1 + drive.len()..]
            );
            url.to_mut().set_path(&path);
        }

        // Lexical parents and joins stop at `file:///C:`, the drive root. `Url::to_file_path`
        // renders that URI as the drive-relative path `C:` (and debug-asserts that its result is
        // absolute), so give the root its separator.
        let path = match url.path().as_bytes() {
            [b'/', drive, b':'] if url.host_str().is_none() && drive.is_ascii_alphabetic() => {
                Ok(PathBuf::from(format!("{}:\\", char::from(*drive))))
            }
            _ => url.to_file_path(),
        }
        .map_err(|()| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )
        })?;
        AbsolutePathBuf::from_absolute_path_checked(path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                PathUriParseError::InvalidFileUriPath {
                    path: self.to_string(),
                },
            )
        })
    }
}

impl From<AbsolutePathBuf> for PathUri {
    fn from(p: AbsolutePathBuf) -> Self {
        Self::from_abs_path(&p)
    }
}

pub(super) fn parse_posix_path(path: &str) -> Option<PathUri> {
    let tail = path.strip_prefix('/')?;
    if path.contains('\0') {
        return Some(PathUri::from_opaque_path_bytes(path.as_bytes()));
    }
    path_uri_from_segments(PathConvention::Posix, /*host*/ None, tail.split('/'))
}

fn parse_windows_path(path: &str) -> Option<PathUri> {
    let bytes = path.as_bytes();
    let uses_namespace = matches!(
        bytes,
        [first, second, namespace @ (b'.' | b'?'), separator, ..]
            if is_windows_separator_byte(*first)
                && is_windows_separator_byte(*second)
                && is_windows_separator_byte(*separator)
                && matches!(*namespace, b'.' | b'?')
    );
    if uses_namespace {
        #[cfg(windows)]
        return Some(
            AbsolutePathBuf::from_absolute_path_checked(path)
                .map(|path| PathUri::from_abs_path(&path))
                .unwrap_or_else(|_| windows_opaque_path_uri(path)),
        );
        #[cfg(not(windows))]
        return Some(windows_opaque_path_uri(path));
    }

    if matches!(
        bytes,
        [drive, b':', separator, ..]
            if drive.is_ascii_alphabetic() && is_windows_separator_byte(*separator)
    ) {
        if path.contains('\0') {
            return Some(windows_opaque_path_uri(path));
        }
        return path_uri_from_segments(
            PathConvention::Windows,
            /*host*/ None,
            std::iter::once(&path[..2]).chain(path[3..].split(is_windows_separator_char)),
        );
    }

    if matches!(bytes, [first, second, ..]
        if is_windows_separator_byte(*first) && is_windows_separator_byte(*second))
    {
        let mut components = path[2..].split(is_windows_separator_char);
        let valid_anchor = |part: &&str| !matches!(*part, "" | "." | "..");
        let host = components.next().filter(valid_anchor)?;
        let share = components.next().filter(valid_anchor)?;
        if path.contains('\0') {
            return Some(windows_opaque_path_uri(path));
        }
        let ordinary = (!host.eq_ignore_ascii_case("localhost"))
            .then(|| {
                path_uri_from_segments(
                    PathConvention::Windows,
                    Some(host),
                    std::iter::once(share).chain(components.clone()),
                )
            })
            .flatten();
        return ordinary.or_else(|| {
            // Preserve the explicitly slash-leading native convention, but
            // normalize ordinary UNC suffixes even on a non-Windows host.
            // Never apply this normalization to the namespaces handled above.
            let separator = if path.starts_with('/') { '/' } else { '\\' };
            let mut normalized = String::new();
            normalized.extend([separator, separator]);
            normalized.push_str(host);
            normalized.push(separator);
            normalized.push_str(share);
            let share_end = normalized.len();
            let mut starts = Vec::new();
            for part in components {
                match part {
                    "" | "." => {}
                    ".." => {
                        if let Some(start) = starts.pop() {
                            normalized.truncate(start);
                        }
                    }
                    part => {
                        starts.push(normalized.len());
                        normalized.push(separator);
                        normalized.push_str(part);
                    }
                }
            }
            if normalized.len() == share_end {
                normalized.push(separator);
            }
            Some(windows_opaque_path_uri(&normalized))
        });
    }

    None
}

fn windows_opaque_path_uri(path: &str) -> PathUri {
    // Exceptional string ingress must use the same checked lexical spelling
    // as native ingress, including mixed UNC separators and the share root.
    // Otherwise the native inverse correctly rejects a noncanonical fallback.
    #[cfg(windows)]
    if let Ok(native) = AbsolutePathBuf::from_absolute_path_checked(path) {
        return PathUri::from_abs_path(&native);
    }
    let path_bytes = path
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    PathUri::from_windows_opaque_path_bytes(&path_bytes)
}
