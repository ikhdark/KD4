//! Independent index/worktree views from Git's NUL-delimited porcelain status.
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::filter_config::disabled_filter_config;
use crate::operations::read::read_git_command_with;
use crate::git_path::relative_git_paths;
use crate::operations::read::spawn_git_read;
use crate::inspection::MAX_INSPECTION_ENTRIES;
use crate::inspection::bounded_warnings;
use crate::inspection::private_index_copy;
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;

const FILTERS_SUPPRESSED: &str = "Configured clean/process filter settings were suppressed. For paths using those filters, the worktree column is not filter-normalized and can differ from ordinary Git status (including clean versus modified).";

#[derive(Clone, Serialize)]
pub struct GitStatusEntry {
    /// Destination/current path. Porcelain -z reports it before the source.
    pub path: String,
    pub original_path: Option<String>,
    /// The exact X and Y columns; a space means unchanged, not unknown.
    pub index_status: String,
    pub worktree_status: String,
}

#[derive(Default, Serialize)]
pub struct GitStatusView {
    pub total_files: usize,
    pub files: Vec<GitStatusEntry>,
    pub truncated: bool,
}

impl GitStatusView {
    fn push(&mut self, entry: &GitStatusEntry, max_files: usize) {
        self.total_files += 1;
        if self.files.len() < max_files {
            self.files.push(entry.clone());
        } else {
            self.truncated = true;
        }
    }
}

#[derive(Serialize)]
pub struct GitStatus {
    #[serde(skip)]
    pub(crate) status_sha256: String,
    pub repository_root: PathBuf,
    pub paths: Vec<String>,
    /// Unique porcelain records, not the sum of the overlapping views.
    pub total_files: usize,
    pub staged: GitStatusView,
    pub unstaged: GitStatusView,
    pub untracked: GitStatusView,
    pub conflicted: GitStatusView,
    pub coherent_snapshot_verified: bool,
    pub warnings: String,
}

impl GitStatus {
    pub(crate) fn push_warning(&mut self, warning: &str) {
        if !self.warnings.is_empty() && !self.warnings.ends_with('\n') {
            self.warnings.push('\n');
        }
        self.warnings.push_str(warning);
    }
}

/// Capture status without allowing Git to refresh the caller's index. Reuse
/// the bounded read/process owner and cancel its blocking work on future drop.
pub async fn inspect_status(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
) -> Result<GitStatus, String> {
    capture_status(cwd, paths, max_files, false).await
}

pub(crate) async fn inspect_status_with_identity(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
) -> Result<GitStatus, String> {
    capture_status(cwd, paths, max_files, true).await
}

/// Display metadata must not run repository filters, probe nested dirty
/// worktrees, or refresh the live index. Keep metadata's configured
/// untracked-file mode and use only the existence of a porcelain record.
pub(crate) async fn has_changes(cwd: PathBuf) -> Result<bool, String> {
    spawn_git_read(move |control| {
        let (_, output, suppressed_filters) = read_status(&cwd, &[], true, control)?;
        let mut changed = false;
        let mut certain_change = false;
        visit_status(&output.stdout, |status, _, _| {
            changed = true;
            // Staged changes and explicit untracked records do not depend
            // on worktree clean/process filters.
            certain_change |= status[0] != b' ';
        })?;
        if suppressed_filters && !certain_change {
            return Err("Git cleanliness is unknown with worktree filters suppressed".into());
        }
        if !changed && !output.stderr.is_empty() {
            return Err(format!(
                "Git cleanliness is unknown after status diagnostics: {}",
                crate::historical::git_diagnostic(&output.stderr)
            ));
        }
        Ok(changed)
    })
    .await
}

async fn capture_status(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
    capture_identity: bool,
) -> Result<GitStatus, String> {
    if !(1..=MAX_INSPECTION_ENTRIES).contains(&max_files) || paths.len() > 64 {
        return Err("Git status requires max_files 1..1000 and at most 64 paths".into());
    }
    let paths = relative_git_paths(&paths)?;
    spawn_git_read(move |control| {
        let (root, output, filters_suppressed) = read_status(&cwd, &paths, false, control)?;
        let mut result = GitStatus {
            status_sha256: if capture_identity {
                crate::working_tree::hex(Sha256::digest(&output.stdout))
            } else {
                String::new()
            },
            repository_root: root,
            paths,
            total_files: 0,
            staged: GitStatusView::default(),
            unstaged: GitStatusView::default(),
            untracked: GitStatusView::default(),
            conflicted: GitStatusView::default(),
            coherent_snapshot_verified: false,
            warnings: bounded_warnings(&output.stderr),
        };
        if filters_suppressed {
            result.push_warning(FILTERS_SUPPRESSED);
        }
        visit_status(&output.stdout, |xy, path, original_path| {
            result.total_files += 1;
            let entry = GitStatusEntry {
                path: path.to_owned(),
                original_path: original_path.map(str::to_owned),
                index_status: (xy[0] as char).to_string(),
                worktree_status: (xy[1] as char).to_string(),
            };
            if xy == *b"??" {
                result.untracked.push(&entry, max_files);
            } else if matches!(&xy, b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU") {
                result.conflicted.push(&entry, max_files);
            } else {
                if xy[0] != b' ' {
                    result.staged.push(&entry, max_files);
                }
                if xy[1] != b' ' {
                    result.unstaged.push(&entry, max_files);
                }
            }
        })?;
        Ok(result)
    })
    .await
}

fn read_status(
    cwd: &Path,
    paths: &[String],
    metadata_only: bool,
    control: &GitCommandControl,
) -> Result<(PathBuf, std::process::Output, bool), String> {
    let root = repository_root(cwd, control)?;
    let filters = disabled_filter_config(&root, control)?;
    let (_directory, index) = private_index_copy(&root, control)?;
    let mut args = vec![
        "--literal-pathspecs",
        "-c",
        "core.splitIndex=false",
        "-c",
        "core.safecrlf=false",
        "-c",
        "status.renameLimit=1000",
        "status",
        "--porcelain=v1",
        "-z",
        "--ignored=no",
        // The parent filter configuration does not cover child repositories.
        // Keep gitlink commit changes but never probe child worktree dirtiness.
        "--ignore-submodules=dirty",
    ];
    if metadata_only {
        // Rename pairing cannot change whether at least one change exists.
        args.push("--no-renames");
    } else {
        args.extend(["--untracked-files=all", "--find-renames=50%"]);
    }
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    #[cfg(windows)]
    crate::inspection::check_inspection_argv(&args)?;
    let output = read_git_command_with(
        &root,
        &args,
        Some(&index),
        &filters,
        8 * 1024 * 1024,
        control,
    )?;
    if !output.status.success() {
        return Err(format!(
            "Git status failed: {}",
            crate::historical::git_diagnostic(&output.stderr)
        ));
    }
    Ok((root, output, !filters.is_empty()))
}

fn visit_status(
    bytes: &[u8],
    mut visit: impl FnMut([u8; 2], &str, Option<&str>),
) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "Git status requires UTF-8 paths")?;
    let text = text
        .strip_suffix('\0')
        .ok_or("unterminated Git status record")?;
    let mut records = text.split('\0');
    while let Some(record) = records.next() {
        let header = record.as_bytes();
        if header.len() < 4
            || header[2] != b' '
            || !header[..2].iter().all(|byte| b" MADRCUT?".contains(byte))
            || header[..2] == *b"  "
            || (header[..2].contains(&b'?') && header[..2] != *b"??")
        {
            return Err("invalid Git porcelain status record".into());
        }
        let original_path = if header[..2].iter().any(|byte| matches!(byte, b'R' | b'C')) {
            Some(
                records
                    .next()
                    .filter(|path| !path.is_empty())
                    .ok_or("missing Git status rename/copy source path")?,
            )
        } else {
            None
        };
        visit([header[0], header[1]], &record[3..], original_path);
    }
    Ok(())
}
