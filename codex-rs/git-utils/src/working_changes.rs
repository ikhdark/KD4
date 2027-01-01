//! Lists the files that differ between a commit and the working tree, with their committed text.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::git_path::repository_root;
use crate::inspection::DiffComparison;
use crate::inspection::DiffRequest;
use crate::inspection::MAX_INSPECTION_ENTRIES;
use crate::inspection::inspect_diff;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command_with_input;
use crate::operations::read::spawn_git_read;
use crate::revision::resolve_read_revision;

const LIST_LIMIT: usize = 8 * 1024 * 1024;
const TEXT_LIMIT: usize = 64 * 1024 * 1024;

pub struct WorkingChanges {
    pub repository_root: PathBuf,
    pub commit_oid: String,
    pub files: Vec<ChangedFile>,
    /// Changed files without committed UTF-8 text: binary files and submodules.
    pub not_text: Vec<String>,
    /// Git reported more changed files than one listing holds.
    pub truncated: bool,
}

pub struct ChangedFile {
    /// Relative to the repository root, with `/`.
    pub path: String,
    /// `None` for a file that the commit does not have.
    pub committed: Option<String>,
}

/// Changes of tracked files since `base` (default `HEAD`), staged or not, and untracked files.
/// Only paths that `wanted` accepts are read.
pub async fn working_changes(
    cwd: PathBuf,
    base: Option<String>,
    wanted: impl Fn(&str) -> bool + Send + 'static,
) -> Result<WorkingChanges, String> {
    let mut paths = BTreeSet::new();
    let mut truncated = false;
    let mut comparisons = vec![(DiffComparison::Staged, None), (DiffComparison::Unstaged, None)];
    if let Some(base) = &base {
        comparisons.push((DiffComparison::Revisions, Some(base.clone())));
    }
    for (comparison, base) in comparisons {
        let request = DiffRequest::listing(comparison, base);
        let diff = inspect_diff(cwd.clone(), request).await?;
        truncated |= diff.files_truncated;
        for file in diff.files {
            paths.insert(file.old_path);
            paths.insert(file.new_path);
        }
    }
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let commit_oid = resolve_read_revision(&root, base.as_deref().unwrap_or("HEAD"), control)?;
        let untracked =
            read_git(&root, &["ls-files", "--others", "--exclude-standard", "-z"], LIST_LIMIT, control)?;
        paths.extend(untracked.split('\0').map(str::to_owned));
        // A line break would split the request to Git in two.
        paths.retain(|path| !path.is_empty() && path != "/dev/null" && !path.contains('\n') && wanted(path));
        truncated |= paths.len() > MAX_INSPECTION_ENTRIES;
        let paths: Vec<String> = paths.into_iter().take(MAX_INSPECTION_ENTRIES).collect();
        let request: String = paths.iter().map(|path| format!("{commit_oid}:{path}\n")).collect();
        let output = read_git_command_with_input(
            &root,
            &["cat-file", "--batch"],
            None,
            &[],
            TEXT_LIMIT,
            control,
            Some(request.as_bytes()),
        )?;
        if !output.status.success() {
            return Err(format!("Git read failed: {}", git_diagnostic(&output.stderr)));
        }
        let mut files = Vec::with_capacity(paths.len());
        let mut not_text = Vec::new();
        let mut rest = output.stdout.as_slice();
        for path in paths {
            match next_object(&mut rest)? {
                Object::Missing => files.push(ChangedFile { path, committed: None }),
                Object::Blob(bytes) => match std::str::from_utf8(bytes) {
                    Ok(text) => files.push(ChangedFile { path, committed: Some(text.to_owned()) }),
                    Err(_) => not_text.push(path),
                },
                Object::Other => not_text.push(path),
            }
        }
        Ok(WorkingChanges { repository_root: root, commit_oid, files, not_text, truncated })
    })
    .await
}

enum Object<'a> {
    Blob(&'a [u8]),
    Missing,
    Other,
}

/// One answer of `cat-file --batch`: `<oid> <type> <size>`, the content and a line break,
/// or `<request> missing`.
fn next_object<'a>(rest: &mut &'a [u8]) -> Result<Object<'a>, String> {
    let malformed = || "invalid answer of git cat-file --batch".to_string();
    let end = rest.iter().position(|byte| *byte == b'\n').ok_or_else(malformed)?;
    let header = std::str::from_utf8(&rest[..end]).map_err(|_| malformed())?;
    *rest = &rest[end + 1..];
    if header.ends_with(" missing") {
        return Ok(Object::Missing);
    }
    let mut fields = header.rsplitn(3, ' ');
    let size: usize = fields.next().and_then(|size| size.parse().ok()).ok_or_else(malformed)?;
    let kind = fields.next().ok_or_else(malformed)?;
    let content = rest.get(..size).ok_or_else(malformed)?;
    *rest = rest.get(size + 1..).ok_or_else(malformed)?;
    Ok(if kind == "blob" { Object::Blob(content) } else { Object::Other })
}
