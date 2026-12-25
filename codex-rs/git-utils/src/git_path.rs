//! Owns converting between native paths and the path records Git reads or prints.

use std::path::PathBuf;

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
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(std::str::from_utf8(bytes).map_err(|error| error.to_string())?))
    }
}
