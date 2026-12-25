//! Owns converting between native paths and the path records Git reads or prints.

use std::ffi::OsString;
use std::path::PathBuf;
use std::str::Utf8Error;

use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;
use crate::operations::read::spawn_git_read;

pub(crate) fn relative_git_path(path: &str) -> Result<String, String> {
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    #[cfg(not(windows))]
    let path = path.to_string();
    if path.is_empty()
        || path.contains(['\0', ':', '\n', '\r'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("Git path must be repository-root-relative, without empty, . or .. components".into());
    }
    Ok(path)
}

pub(crate) fn relative_git_paths(paths: &[String]) -> Result<Vec<String>, String> {
    paths.iter().map(|path| relative_git_path(path)).collect()
}

/// Resolve Git's effective core.ignoreCase using the bounded local read
/// owner. Unset means false; an invalid value is not an unset value.
pub async fn repository_ignore_case(root: PathBuf) -> Result<bool, String> {
    spawn_git_read(move |control| {
        let output = read_git_command(
            &root, &["config", "--bool", "--get", "core.ignoreCase"], 4096, control,
        )?;
        if output.status.success() {
            return match output.stdout.as_slice() {
                b"true\n" | b"true\r\n" => Ok(true),
                b"false\n" | b"false\r\n" => Ok(false),
                _ => Err("invalid Git core.ignoreCase result".into()),
            };
        }
        if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
            return Ok(false);
        }
        Err(format!("cannot resolve Git core.ignoreCase: {}", git_diagnostic(&output.stderr)))
    }).await
}

pub(crate) fn path_from_git_bytes(bytes: &[u8]) -> Result<PathBuf, String> {
    if bytes.contains(&0) {
        return Err("invalid Git path record".into());
    }
    os_string_from_git_bytes(bytes)
        .map(PathBuf::from)
        .map_err(|error| error.to_string())
}

/// Decode bytes Git printed. On Windows they must be UTF-8.
pub(crate) fn os_string_from_git_bytes(bytes: &[u8]) -> Result<OsString, Utf8Error> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(bytes).to_os_string())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).map(OsString::from)
    }
}

/// The path in one line Git printed: exactly one line ending is removed, since
/// the path itself may end in one. None without a line ending or a path.
pub(crate) fn git_path_line(line: &[u8]) -> Option<&[u8]> {
    let path = line.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    (!path.is_empty()).then_some(path)
}
