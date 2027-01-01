//! Owns putting untracked files into a private index, so that Git compares them as new files.

use std::path::Path;

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command_with_input;

const LIST_LIMIT: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 1000;
/// Git reads each file whole, and the patch repeats it. More than this leaves little of the capture
/// for the tracked changes.
const MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Lists the untracked files below `paths` in `index`, without writing an object, and returns
/// those that were left out.
pub(super) fn list_in_index(
    root: &Path,
    index: &Path,
    paths: &[String],
    control: &GitCommandControl,
) -> Result<Vec<String>, String> {
    let mut args = vec!["--literal-pathspecs", "ls-files", "--others", "--exclude-standard", "-z", "--"];
    args.extend(paths.iter().map(String::as_str));
    let untracked = read_git(root, &args, LIST_LIMIT, control)?;
    let (mut listed, mut omitted, mut bytes) = (Vec::new(), Vec::new(), 0u64);
    // A name with a final `/` is another repository, which is no file of this one.
    for path in untracked.split_terminator('\0').filter(|path| !path.ends_with('/')) {
        let size = std::fs::symlink_metadata(root.join(path)).map_or(0, |file| file.len());
        if listed.len() < MAX_FILES && bytes.saturating_add(size) <= MAX_BYTES {
            bytes += size;
            listed.push(path);
        } else {
            omitted.push(path.to_owned());
        }
    }
    if listed.is_empty() {
        return Ok(omitted);
    }
    // The entry names an object that need not exist: the file never matches the recorded times, so
    // Git reads the file instead.
    let object = read_git(root, &["hash-object", "-t", "blob", "--stdin"], 1024, control)?;
    let entries = listed.iter().map(|path| format!("100644 {}\t{path}\0", object.trim())).collect::<String>();
    let output = read_git_command_with_input(
        root,
        &["-c", "core.splitIndex=false", "update-index", "-z", "--index-info"],
        Some(index),
        &[],
        LIST_LIMIT,
        control,
        Some(entries.as_bytes()),
    )?;
    if !output.status.success() {
        return Err(format!("Git could not list the untracked files: {}", git_diagnostic(&output.stderr)));
    }
    Ok(omitted)
}