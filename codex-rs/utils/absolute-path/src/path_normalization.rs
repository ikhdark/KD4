use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;

pub fn normalize_for_path_comparison(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    path.as_ref().canonicalize()
}

/// Compare paths after applying Codex's filesystem normalization.
///
/// If either path cannot be canonicalized, compare native components after
/// simplifying safe Windows verbatim prefixes. Do not fold case in this
/// fallback: a Windows directory can distinguish names by case.
pub fn paths_match_after_normalization(left: impl AsRef<Path>, right: impl AsRef<Path>) -> bool {
    let left = left.as_ref();
    let right = right.as_ref();
    if left == right {
        return true;
    }
    if let Ok(canonical_left) = normalize_for_path_comparison(left)
        && let Ok(canonical_right) = normalize_for_path_comparison(right)
    {
        return canonical_left == canonical_right;
    }
    normalize_path_for_platform(left) == normalize_path_for_platform(right)
}

pub fn normalize_for_native_workdir(path: impl AsRef<Path>) -> PathBuf {
    normalize_path_for_platform(path.as_ref()).into_owned()
}

fn must_preserve_namespace(path: &Path) -> bool {
    // dunce checks only the final extension for DOS devices. A verbatim
    // component such as NUL.tools.exe must not become an ordinary device.
    path.to_str().is_some_and(|raw| {
        raw.starts_with(r"\\?\") && normalize_windows_device_path(raw).is_none()
    })
}

pub(super) fn canonicalize_native(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if !must_preserve_namespace(&canonical) {
        let simplified = dunce::simplified(&canonical);
        if simplified != canonical {
            return Ok(simplified.to_path_buf());
        }
    }
    Ok(canonical)
}

pub(super) fn normalize_path_for_platform(path: &Path) -> Cow<'_, Path> {
    if must_preserve_namespace(path) {
        return Cow::Borrowed(path);
    }
    #[cfg(windows)]
    if matches!(path.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::VerbatimUNC(_, _)))
        && let Some(raw) = path.to_str()
        && let Some(tail) = raw.strip_prefix(r"\\?\UNC\")
        && raw.encode_utf16().count() <= 260
    {
        let probe = PathBuf::from(format!(r"\\?\C:\{tail}"));
        if dunce::simplified(&probe) != probe {
            return Cow::Owned(PathBuf::from(format!(r"\\{tail}")));
        }
    }
    Cow::Borrowed(dunce::simplified(path))
}

/// Simplify device syntax only when ordinary Windows parsing preserves identity.
/// None means the caller must retain the original spelling.
pub fn normalize_windows_device_path(path: &str) -> Option<String> {
    let tail = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\\.\"))?;
    let (normalized, components, unc) = if let Some(unc) = tail.strip_prefix(r"UNC\") {
        (format!(r"\\{unc}"), unc, true)
    } else if is_windows_drive_absolute_path(tail) && tail.as_bytes()[2] == b'\\' {
        (tail.to_owned(), &tail[3..], false)
    } else {
        return None;
    };
    if path.encode_utf16().count() > 260 {
        return None;
    }
    let components = components.strip_suffix('\\').unwrap_or(components);
    if unc && components.split('\\').count() < 2 {
        return None;
    }
    if (!components.is_empty() || unc)
        && !components
            .split('\\')
            .all(ordinary_windows_component_is_safe)
    {
        return None;
    }
    Some(normalized)
}

pub fn ordinary_windows_component_is_safe(component: &str) -> bool {
    if component.is_empty()
        || component.encode_utf16().count() > 255
        || component.ends_with(['.', ' '])
        || component.bytes().any(|ch| {
            ch < 32 || matches!(ch, b'<' | b'>' | b':' | b'"' | b'/' | b'|' | b'?' | b'*')
        })
    {
        return false;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return false;
    }
    !["COM", "LPT"].iter().any(|prefix| {
        stem.get(..3)
            .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
            && stem.get(3..).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
    })
}

fn is_windows_drive_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Check literal operands without treating the question mark in a Windows
/// verbatim drive or UNC prefix as a glob. Never rewrite the actual operand.
pub fn has_path_wildcards(path: &str) -> bool {
    #[cfg(windows)]
    if let Some(tail) = path.strip_prefix(r"\\?\")
        // Verbatim paths never translate '/' into a separator. In particular,
        // it cannot form part of a server or share name in a UNC prefix.
        && !tail.contains('/')
        && (is_windows_drive_absolute_path(tail)
            || tail.strip_prefix(r"UNC\").is_some_and(|unc| {
                let mut parts = unc.split('\\');
                let anchor = |part: &str| !matches!(part, "" | "." | "..");
                parts.next().is_some_and(anchor) && parts.next().is_some_and(anchor)
            }))
    {
        return tail.contains(['*', '?']);
    }
    path.contains(['*', '?'])
}

/// Return whether `path` is absolute according to Windows path syntax.
pub fn is_windows_absolute_path(path: &str) -> bool {
    if is_windows_drive_absolute_path(path) {
        return true;
    }
    let bytes = path.as_bytes();
    let is_sep = |ch| matches!(ch, b'\\' | b'/');
    let [first, second, ..] = bytes else {
        return false;
    };
    if !is_sep(*first) || !is_sep(*second) {
        return false;
    }
    let has_unc_components = |tail: &[u8], sep: fn(u8) -> bool| {
        let mut parts = tail.split(|&ch| sep(ch));
        parts.next().is_some_and(|part| !part.is_empty())
            && parts.next().is_some_and(|part| !part.is_empty())
    };
    // In the verbatim namespace a forward slash is not a separator.
    if let Some(tail) = path.strip_prefix(r"\\?\") {
        if let Some(unc) = tail.strip_prefix(r"UNC\") {
            return has_unc_components(unc.as_bytes(), |ch| ch == b'\\');
        }
        if let [drive, b':', rest @ ..] = tail.as_bytes()
            && drive.is_ascii_alphabetic()
        {
            return rest.first() == Some(&b'\\');
        }
        return !tail.is_empty() && !tail.starts_with('\\');
    }
    if let [b'.', sep, tail @ ..] = &bytes[2..]
        && is_sep(*sep)
    {
        return tail.first().is_some_and(|&ch| !is_sep(ch));
    }
    has_unc_components(&bytes[2..], is_sep)
}
