//! Owns the spelling of paths for Win32 calls that Rust's standard library does not wrap.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::Prefix;

/// Win32 refuses a longer path, its terminator included, unless it has the verbatim prefix.
const MAX_PATH: usize = 260;

/// NUL-terminated. The standard library opens long paths without a manifest entry, so a
/// native call on the same file has to do so too. Short paths keep their spelling.
pub(crate) fn windows_path_z(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains an interior NUL",
        ));
    }
    let absolute = std::path::absolute(path)?;
    let absolute_wide = absolute.as_os_str().encode_wide();
    if absolute_wide.clone().count() >= MAX_PATH
        && let Some(Component::Prefix(prefix)) = absolute.components().next()
    {
        // Replaces the separators that begin a network path.
        let (verbatim, replaced) = match prefix.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC\", 2),
            _ => ("", 0),
        };
        wide = OsStr::new(verbatim).encode_wide().chain(absolute_wide.skip(replaced)).collect();
    }
    wide.push(0);
    Ok(wide)
}
