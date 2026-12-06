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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use bstr::ByteVec;

    use super::{file_name_start, file_name_ext_start, normalize_path};

    macro_rules! name {
        ($name:ident, $path:expr, $expected:expr) => {
            #[test]
            fn $name() {
                let bs = Vec::from($path);
                assert_eq!($expected.as_bytes(), &bs[file_name_start(&bs)..]);
            }
        };
    }

    name!(name1, "foo/bar", "bar");
    name!(name2, "foo", "foo");
    name!(name3, "foo/..", "..");
    name!(name4, "", "");
    name!(name5, "foo/", "");

    macro_rules! ext {
        ($name:ident, $file_name:expr, $ext:expr) => {
            #[test]
            fn $name() {
                let bs = Vec::from($file_name);
                assert_eq!($ext.as_bytes(), &bs[file_name_ext_start(&bs)..]);
            }
        };
    }

    ext!(ext1, "foo.rs", ".rs");
    ext!(ext2, ".rs", ".rs");
    ext!(ext3, "..rs", ".rs");
    ext!(ext4, "", "");
    ext!(ext5, "foo", "");
    ext!(ext6, "..", ".");

    macro_rules! normalize {
        ($name:ident, $path:expr, $expected:expr) => {
            #[test]
            fn $name() {
                let bs = Vec::from_slice($path);
                let got = normalize_path(Cow::Owned(bs));
                assert_eq!($expected.to_vec(), got.into_owned());
            }
        };
    }

    normalize!(normal1, b"foo", b"foo");
    normalize!(normal2, b"foo/bar", b"foo/bar");
    #[cfg(unix)]
    normalize!(normal3, b"foo\\bar", b"foo\\bar");
    #[cfg(not(unix))]
    normalize!(normal3, b"foo\\bar", b"foo/bar");
    #[cfg(unix)]
    normalize!(normal4, b"foo\\bar/baz", b"foo\\bar/baz");
    #[cfg(not(unix))]
    normalize!(normal4, b"foo\\bar/baz", b"foo/bar/baz");

    #[cfg(windows)]
    #[test]
    fn windows_normalize_preserves_path_bytes_and_cow_storage() {
        let forward = "srá/資料/file.rs".as_bytes();
        assert!(matches!(normalize_path(Cow::Borrowed(forward)),
            Cow::Borrowed(bytes) if std::ptr::eq(bytes, forward)));

        // Keep the prefix, existing forward slashes, arbitrary non-UTF-8
        // bytes, and the exact number of separators.
        let mixed = b"prefix\\\xff//dir\\\\file\\";
        let expected = b"prefix/\xff//dir//file/";
        assert!(matches!(normalize_path(Cow::Borrowed(mixed)),
            Cow::Owned(bytes) if bytes == expected));
        let owned = mixed.to_vec();
        let allocation = owned.as_ptr();
        assert!(matches!(normalize_path(Cow::Owned(owned)),
            Cow::Owned(bytes) if bytes == expected && bytes.as_ptr() == allocation));
    }
}
