//! Owns whether the files of a repository contain a text.

use std::path::PathBuf;

use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;
use crate::operations::read::spawn_git_read;

const CAPTURE_LIMIT: usize = 64 * 1024;

/// Searches the tracked and the new files as they are on disk, without ignored and binary ones.
pub async fn mentions_any(root: PathBuf, texts: Vec<String>) -> Result<bool, String> {
    spawn_git_read(move |control| {
        let mut args = vec!["grep", "--quiet", "-I", "--ignore-case", "--fixed-strings", "--untracked"];
        for text in &texts {
            args.extend(["-e", text]);
        }
        let output = read_git_command(&root, &args, CAPTURE_LIMIT, control)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) if output.stderr.is_empty() => Ok(false),
            _ => Err(format!("Git text search failed ({}): {}", output.status, git_diagnostic(&output.stderr))),
        }
    })
    .await
}
