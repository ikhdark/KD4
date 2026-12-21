//! Host-owned source scope for the retained review engine. No model-authored freshness claims.

mod validation;

use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crate::branch::merge_base_with_resolved_head;
use crate::historical::disabled_filter_config;
use crate::historical::read_git;
use crate::historical::read_git_command;
use crate::historical::read_git_command_with;
use crate::historical::resolve_read_revision;
use crate::historical::valid_oid;
use crate::inspection::private_index_copy;
use crate::operations::GitCommandControl;
use crate::operations::resolve_head;
use crate::operations::resolve_repository_root;
use codex_protocol::protocol::ReviewTarget;
use sha2::Digest;
use sha2::Sha256;
use validation::ReviewValidationControl;

const MAX_GIT_BYTES: usize = 8 * 1024 * 1024;
const MAX_UNTRACKED_BYTES: usize = 64 * 1024 * 1024;
const MAX_UNTRACKED_PATHS: usize = 16_384;

// Untracked snapshots and current-file locations both read a pinned file.
// Keep cancellation checks between chunks and observe one extra byte for growth.
fn read_review_file(
    file: &std::fs::File,
    bytes: &mut Vec<u8>,
    limit: usize,
    check: impl Fn() -> Result<(), String>,
    read_error: impl FnOnce(std::io::Error) -> String,
    too_large: impl FnOnce() -> String,
) -> Result<(), String> {
    let mut file = file.take(limit as u64 + 1);
    bytes.clear();
    let mut chunk = [0; 16 * 1024];
    loop {
        check()?;
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(read_error(error)),
        }
    }
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
enum UntrackedReviewSource {
    Nonregular,
    Symlink([u8; 32]),
    Regular {
        digest: [u8; 32],
        lines: Option<usize>,
        executable: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewSourceScope {
    root: PathBuf,
    head: Option<String>,
    comparison: Vec<String>,
    commit_base: Option<String>,
    diff: Vec<u8>,
    staged_diff: Option<Vec<u8>>,
    untracked: HashMap<String, UntrackedReviewSource>,
    custom: bool,
}

impl ReviewSourceScope {
    /// Immutable revision resolved during capture, shared with prompt rendering.
    pub fn comparison_revision(&self) -> Option<&str> {
        self.comparison.last().map(String::as_str)
    }

    /// Safelisted immutable comparison without `show`'s configurable helpers.
    pub fn commit_diff_command(&self) -> Result<String, String> {
        let base = self
            .commit_base
            .as_deref()
            .ok_or("review scope is not an immutable commit")?;
        let revision = self.comparison_revision().ok_or("missing review commit")?;
        Ok(format!(
            "git --no-replace-objects --no-optional-locks -c core.fsmonitor=false diff --no-ext-diff --no-textconv --no-color --no-renames --no-relative {base} {revision} --"
        ))
    }

    fn read_commit_base(
        root: &Path,
        revision: &str,
        control: &GitCommandControl,
    ) -> Result<String, String> {
        // Read the physical header. Traversal views suppress shallow parents
        // and can apply local grafts, neither of which makes a commit a root.
        let output = read_git_command(
            root,
            &["cat-file", "commit", revision],
            MAX_GIT_BYTES,
            control,
        )?;
        if !output.status.success() {
            return Err(format!(
                "Git review commit header read failed: {}",
                crate::historical::git_diagnostic(&output.stderr)
            ));
        }
        for header in output.stdout.split(|&byte| byte == b'\n') {
            if header.is_empty() {
                break;
            }
            if let Some(parent) = header.strip_prefix(b"parent ") {
                let parent = std::str::from_utf8(parent).map_err(|error| error.to_string())?;
                if !valid_oid(parent) {
                    return Err("Git review commit has an invalid first parent".into());
                }
                return Ok(parent.to_owned());
            }
        }

        // Without -w, this computes the repository-format empty tree ID
        // without writing an object. The read owner supplies empty stdin.
        let base = read_git(root, &["hash-object", "-t", "tree", "--stdin"], 1024, control)?;
        let base = base.trim();
        if !valid_oid(base) {
            return Err("Git did not return a valid empty tree for the root commit".into());
        }
        Ok(base.to_owned())
    }

    fn read_untracked(
        root: &Path,
        validation: Option<&ReviewValidationControl>,
    ) -> Result<HashMap<String, UntrackedReviewSource>, String> {
        let control = match validation {
            Some(validation) => validation.start_git()?,
            None => GitCommandControl::new(),
        };
        let inventory = read_git(
            root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            MAX_GIT_BYTES,
            &control,
        )?;
        let track_file_mode = crate::historical::track_worktree_file_mode(root, &control)?;
        let check = || validation.map_or(Ok(()), ReviewValidationControl::check);
        let mut snapshots = HashMap::new();
        let mut remaining = MAX_UNTRACKED_BYTES;
        let mut bytes = Vec::new();
        for (index, name) in inventory.split_terminator('\0').enumerate() {
            check()?;
            if index >= MAX_UNTRACKED_PATHS {
                return Err("review untracked source exceeds 16,384 paths".into());
            }
            let relative = Path::new(name);
            if relative.as_os_str().is_empty()
                || relative
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(format!("Git returned a non-relative untracked path: {name}"));
            }
            let path = root.join(relative);
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|error| format!("cannot inspect untracked review source {name}: {error}"))?;
            let snapshot = if metadata.is_file() {
                let limit = remaining.min(MAX_GIT_BYTES);
                let too_large = || format!("untracked review source {name} exceeds the 8 MiB per-file or 64 MiB total limit");
                if metadata.len() > limit as u64 {
                    return Err(too_large());
                }
                // Git's path inventory and the read are separate operations;
                // never follow a substituted symlink or read a special file.
                let read_error = |error| format!("cannot read untracked review source {name}: {error}");
                let file = codex_file_system::open_regular_file_no_follow(&path).map_err(read_error)?;
                let metadata = file.metadata().map_err(|error| error.to_string())?;
                let executable = track_file_mode && crate::historical::worktree_is_executable(&metadata);
                read_review_file(&file, &mut bytes, limit, check, read_error, too_large)?;
                remaining -= bytes.len();
                UntrackedReviewSource::Regular {
                    digest: Sha256::digest(&bytes).into(),
                    lines: std::str::from_utf8(&bytes).ok().map(|text| text.lines().count()),
                    executable,
                }
            } else if metadata.file_type().is_symlink() {
                let parent = path.parent().ok_or("invalid untracked source path")?;
                let _parents = codex_file_system::lock_directory_chain(parent)
                    .map_err(|error| error.to_string())?;
                let target = std::fs::read_link(&path).map_err(|error| error.to_string())?;
                let target = target.as_os_str().as_encoded_bytes();
                if target.len() > remaining {
                    return Err("untracked review symlink targets exceed the total byte limit".into());
                }
                remaining -= target.len();
                UntrackedReviewSource::Symlink(Sha256::digest(target).into())
            } else {
                UntrackedReviewSource::Nonregular
            };
            snapshots.insert(name.to_owned(), snapshot);
        }
        Ok(snapshots)
    }

    pub fn capture(cwd: &Path, target: &ReviewTarget) -> Result<Self, String> {
        let custom = matches!(target, ReviewTarget::Custom { .. });
        // A custom prompt can contain all its source and need not name a Git repository.
        let root = if custom {
            cwd.to_path_buf()
        } else {
            resolve_repository_root(cwd).map_err(|error| error.to_string())?
        };
        let head = if custom {
            None
        } else {
            resolve_head(&root).map_err(|error| error.to_string())?
        };
        let mut commit_base = None;
        let comparison = match target {
            ReviewTarget::UncommittedChanges => std::iter::once("diff".into())
                .chain(head.clone()).collect(),
            ReviewTarget::BaseBranch { branch } => vec![
                "diff".into(),
                merge_base_with_resolved_head(
                    &root,
                    head.as_deref(),
                    branch,
                    &GitCommandControl::new(),
                )
                .map_err(|error| error.to_string())?
                .ok_or("review base could not be resolved")?,
            ],
            ReviewTarget::Commit { sha, .. } => {
                let revision = resolve_read_revision(&root, sha, &GitCommandControl::new())?;
                let base = Self::read_commit_base(&root, &revision, &GitCommandControl::new())?;
                commit_base = Some(base.clone());
                vec!["diff".into(), base, revision]
            }
            ReviewTarget::Custom { .. } => Vec::new(),
        };
        let diff = if custom {
            Vec::new()
        } else {
            Self::read_diff(
                &root,
                &comparison,
                /*worktree*/ commit_base.is_none(),
                &GitCommandControl::new(),
            )?
        };
        let untracked = if matches!(target, ReviewTarget::UncommittedChanges) {
            Self::read_untracked(&root, None)?
        } else {
            HashMap::new()
        };
        let staged_diff = if matches!(target, ReviewTarget::UncommittedChanges) {
            Some(Self::read_diff(
                &root,
                &["diff".into(), "--cached".into()],
                /*worktree*/ false,
                &GitCommandControl::new(),
            )?)
        } else { None };
        Ok(Self {
            root,
            head,
            comparison,
            commit_base,
            diff,
            staged_diff,
            untracked,
            custom,
        })
    }

    fn read_diff(
        root: &Path,
        comparison: &[String],
        worktree: bool,
        control: &GitCommandControl,
    ) -> Result<Vec<u8>, String> {
        let filters = if worktree {
            disabled_filter_config(root, control)?
        } else {
            Vec::new()
        };
        let index = if worktree {
            Some(private_index_copy(root, control)?)
        } else {
            None
        };
        let mut args = vec!["-c", "core.quotePath=true"];
        if worktree {
            args.extend(["-c", "core.splitIndex=false", "-c", "core.safecrlf=false"]);
        }
        args.extend(comparison.iter().map(String::as_str));
        if worktree {
            // Keep changes to the gitlink, but do not enter the child
            // worktree: parent filter suppression does not cover it.
            args.push("--ignore-submodules=dirty");
        }
        args.extend([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--full-index",
            "--no-relative",
            "--unified=0",
            "--inter-hunk-context=0",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--",
        ]);
        let output = read_git_command_with(
            root,
            &args,
            index.as_ref().map(|(_, path)| path.as_path()),
            &filters,
            MAX_GIT_BYTES,
            control,
        )?;
        if !output.status.success() {
            return Err(format!(
                "Git review diff failed: {}",
                crate::historical::git_diagnostic(&output.stderr)
            ));
        }
        Ok(output.stdout)
    }
}
