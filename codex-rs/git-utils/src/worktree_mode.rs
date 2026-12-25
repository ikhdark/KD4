//! Owns how a worktree file's executable bit is interpreted under core.filemode.

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;

pub(crate) fn track_worktree_file_mode(
    root: &std::path::Path,
    control: &GitCommandControl,
) -> Result<bool, String> {
    if !cfg!(unix) {
        return Ok(false);
    }
    let output = read_git_command(root, &["config", "--bool", "--get", "core.filemode"], 1024, control)?;
    if output.status.success() {
        return match std::str::from_utf8(&output.stdout).ok().map(str::trim) {
            Some("true") => Ok(true),
            Some("false") => Ok(false),
            _ => Err("invalid Git core.filemode setting".into()),
        };
    }
    if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
        return Ok(true);
    }
    Err(format!("cannot resolve Git core.filemode: {}", git_diagnostic(&output.stderr)))
}

pub(crate) fn worktree_is_executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}
