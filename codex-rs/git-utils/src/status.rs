//! Whether a repository has any change, read from Git's NUL-delimited porcelain status.

use std::path::PathBuf;

use crate::filter_config::disabled_filter_config;
use crate::git_path::repository_root;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command_with;
use crate::operations::read::spawn_git_read;
use crate::private_index::private_index_copy;

/// Display metadata must not run repository filters, probe nested dirty
/// worktrees, or refresh the live index. Keep metadata's configured
/// untracked-file mode and use only the existence of a porcelain record.
pub(crate) async fn has_changes(cwd: PathBuf) -> Result<bool, String> {
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let filters = disabled_filter_config(&root, control)?;
        let (_directory, index) = private_index_copy(&root, control)?;
        let output = read_git_command_with(
            &root,
            &[
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.safecrlf=false",
                "status",
                "--porcelain=v1",
                "-z",
                "--ignored=no",
                // The parent filter configuration does not cover child repositories.
                // Keep gitlink commit changes but never probe child worktree dirtiness.
                "--ignore-submodules=dirty",
                // Rename pairing cannot change whether at least one change exists.
                "--no-renames",
                "--",
            ],
            Some(&index),
            &filters,
            8 * 1024 * 1024,
            control,
        )?;
        if !output.status.success() {
            return Err(format!("Git status failed: {}", git_diagnostic(&output.stderr)));
        }
        let mut changed = false;
        let mut certain_change = false;
        visit_status(&output.stdout, |status| {
            changed = true;
            // Staged changes and explicit untracked records do not depend
            // on worktree clean/process filters.
            certain_change |= status[0] != b' ';
        })?;
        if !filters.is_empty() && !certain_change {
            return Err("Git cleanliness is unknown with worktree filters suppressed".into());
        }
        if !changed && !output.stderr.is_empty() {
            return Err(format!(
                "Git cleanliness is unknown after status diagnostics: {}",
                git_diagnostic(&output.stderr)
            ));
        }
        Ok(changed)
    })
    .await
}

/// The index and worktree columns of every record. Without rename pairing a record is one path.
fn visit_status(bytes: &[u8], mut visit: impl FnMut([u8; 2])) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "Git status requires UTF-8 paths")?;
    let text = text
        .strip_suffix('\0')
        .ok_or("unterminated Git status record")?;
    for record in text.split('\0') {
        let header = record.as_bytes();
        if header.len() < 4
            || header[2] != b' '
            || !header[..2].iter().all(|byte| b" MADUT?".contains(byte))
            || header[..2] == *b"  "
            || (header[..2].contains(&b'?') && header[..2] != *b"??")
        {
            return Err("invalid Git porcelain status record".into());
        }
        visit([header[0], header[1]]);
    }
    Ok(())
}
