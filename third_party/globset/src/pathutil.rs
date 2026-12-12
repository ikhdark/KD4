use std::borrow::Cow;

use bstr::ByteSlice;

/// Start of the syntactic final component, including `.` and `..`.
pub(crate) fn file_name_start(path: &[u8]) -> usize {
    path.rfind_byte(b'/').map_or(0, |i| i + 1)
}

/// Start of the glob-matching extension in a final path component.
///
/// Unlike `Path::extension`, this includes the final dot and permits it to
/// be the first or last byte of the component. E.g., `.rs` and `..` have
/// matching extensions of `.rs` and `.` respectively.
pub(crate) fn file_name_ext_start(name: &[u8]) -> usize {
    name.rfind_byte(b'.').unwrap_or(name.len())
}

/// Normalizes a path to use `/` as a separator everywhere, even on platforms
/// that recognize other characters as separators.
#[cfg(unix)]
pub(crate) fn normalize_path(path: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    // UNIX only uses /, so we're good.
    path
}

/// Normalizes a path to use `/` as a separator everywhere, even on platforms
/// that recognize other characters as separators.
#[cfg(windows)]
pub(crate) fn normalize_path(mut path: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    // On Windows only backslashes need rewriting. Find the first one without
    // visiting each byte in Rust, and avoid copying already normalized paths.
    if let Some(first) = path.find_byte(b'\\') {
        for byte in &mut path.to_mut()[first..] {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
    }
    path
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn normalize_path(mut path: Cow<[u8]>) -> Cow<[u8]> {
    use std::path::is_separator;

    for i in 0..path.len() {
        if path[i] == b'/' || !is_separator(char::from(path[i])) {
            continue;
        }
        path.to_mut()[i] = b'/';
    }
    path
}
