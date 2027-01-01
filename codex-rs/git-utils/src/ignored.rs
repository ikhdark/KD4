//! Owns which paths of a repository Git ignores.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command_with_input;
use crate::operations::read::spawn_git_read;

const LIST_IGNORED: &[&str] =
    &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"];
const CAPTURE_LIMIT: usize = 8 * 1024 * 1024;

/// Directories whose files are all untracked and ignored, relative to `root`.
/// A directory that matches an ignore rule but holds a tracked file is not one.
pub async fn ignored_directories(root: PathBuf) -> Result<Vec<String>, String> {
    spawn_git_read(move |control| {
        let text = command(
            &root,
            LIST_IGNORED,
            None,
            false,
            control,
        )?;
        Ok(nul_fields(&text)?
            .into_iter()
            .filter_map(|path| path.strip_suffix('/'))
            .map(str::to_owned)
            .collect())
    })
    .await
}

/// Every ignored folder and file of the checkout, relative to `root`, for a caller that is not
/// asynchronous. What lies in an ignored folder is not listed.
pub fn ignored_entries(root: &Path) -> Result<BTreeSet<String>, String> {
    let text = command(root, LIST_IGNORED, None, false, &GitCommandControl::new())?;
    Ok(nul_fields(&text)?.into_iter().map(|path| path.trim_end_matches('/').to_owned()).collect())
}

/// Which of `paths` are untracked and ignored. Both sides are relative to `root`, with `/`.
pub async fn ignored_paths(root: PathBuf, paths: Vec<String>) -> Result<BTreeSet<String>, String> {
    spawn_git_read(move |control| {
        let input = paths
            .iter()
            .flat_map(|path| path.bytes().chain(std::iter::once(0)))
            .collect::<Vec<_>>();
        let text = command(&root, &["check-ignore", "-z", "--stdin"], Some(&input), true, control)?;
        Ok(nul_fields(&text)?.into_iter().map(str::to_owned).collect())
    })
    .await
}

fn command(
    root: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    allow_no_match: bool,
    control: &GitCommandControl,
) -> Result<String, String> {
    let output = read_git_command_with_input(root, args, None, &[], CAPTURE_LIMIT, control, input)?;
    if (!output.status.success() && !(allow_no_match && output.status.code() == Some(1)))
        || !output.stderr.is_empty()
    {
        return Err(format!(
            "Git ignore lookup failed ({}): {}",
            output.status,
            git_diagnostic(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| "Git ignore lookup requires UTF-8 paths".into())
}

fn nul_fields(text: &str) -> Result<Vec<&str>, String> {
    if !text.is_empty() && !text.ends_with('\0') {
        return Err("Incomplete NUL-framed Git response".into());
    }
    Ok(text.split_terminator('\0').collect())
}
