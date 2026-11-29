//! Host-owned source scope for the retained review engine. No model-authored freshness claims.

use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use crate::historical::disabled_filter_config;
use crate::historical::read_git;
use crate::historical::read_git_command;
use crate::historical::read_git_command_with;
use crate::historical::resolve_read_revision;
use crate::historical::valid_oid;
use crate::inspection::private_index_copy;
use crate::merge_base_with_head;
use crate::operations::GitCommandControl;
use crate::operations::resolve_head;
use crate::operations::resolve_repository_root;
use codex_protocol::protocol::ReviewOutputEvent;
use codex_protocol::protocol::ReviewTarget;

const MAX_GIT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewSourceScope {
    root: PathBuf,
    head: Option<String>,
    comparison: Vec<String>,
    commit_base: Option<String>,
    diff: String,
    staged_diff: Option<String>,
    untracked: Vec<String>,
    custom: bool,
}

// Keep the existing per-command deadlines while letting an interrupted review
// stop the active Git subprocess and prevent admission of any later command.
#[derive(Default)]
enum ReviewValidationState {
    #[default]
    Ready,
    Git(GitCommandControl),
    Cancelled,
}

#[derive(Default)]
struct ReviewValidationControl(Mutex<ReviewValidationState>);

impl ReviewValidationControl {
    fn start_git(&self) -> Result<GitCommandControl, String> {
        let mut state = self.0.lock().map_err(|error| error.to_string())?;
        if matches!(*state, ReviewValidationState::Cancelled) {
            return Err("review source validation cancelled".into());
        }
        let control = GitCommandControl::new();
        *state = ReviewValidationState::Git(control.clone());
        Ok(control)
    }

    fn check(&self) -> Result<(), String> {
        let state = self.0.lock().map_err(|error| error.to_string())?;
        if matches!(*state, ReviewValidationState::Cancelled) {
            return Err("review source validation cancelled".into());
        }
        Ok(())
    }

    fn cancel(&self) {
        if let Ok(mut state) = self.0.lock() {
            if let ReviewValidationState::Git(active) = &*state {
                active.cancel();
            }
            *state = ReviewValidationState::Cancelled;
        }
    }
}

struct CancelReviewValidationOnDrop(Arc<ReviewValidationControl>);

impl Drop for CancelReviewValidationOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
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
                String::from_utf8_lossy(&output.stderr).trim()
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

    fn read_untracked(root: &Path, control: &GitCommandControl) -> Result<Vec<String>, String> {
        Ok(read_git(
            root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            MAX_GIT_BYTES,
            control,
        )?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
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
                merge_base_with_head(&root, branch)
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
            String::new()
        } else {
            Self::read_diff(
                &root,
                &comparison,
                /*worktree*/ commit_base.is_none(),
                &GitCommandControl::new(),
            )?
        };
        let untracked = if matches!(target, ReviewTarget::UncommittedChanges) {
            Self::read_untracked(&root, &GitCommandControl::new())?
        } else {
            Vec::new()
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
    ) -> Result<String, String> {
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
        let mut args = Vec::new();
        if worktree {
            args.extend(["-c", "core.splitIndex=false", "-c", "core.safecrlf=false"]);
        }
        args.extend(comparison.iter().map(String::as_str));
        args.extend([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--no-relative",
            "--unified=0",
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
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    /// Validate on the blocking worker. Dropping this future cancels the
    /// worker's source acquisition rather than merely detaching the join.
    pub async fn validate_async(
        self,
        mut output: ReviewOutputEvent,
    ) -> Result<ReviewOutputEvent, String> {
        let control = Arc::new(ReviewValidationControl::default());
        let _cancel_on_drop = CancelReviewValidationOnDrop(Arc::clone(&control));
        tokio::task::spawn_blocking(move || {
            self.validate_with_control(&mut output, &control)?;
            Ok(output)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Validate anchors and reject observable target drift. Supporting evidence is
    /// explicitly unverified: shell/prompt reads do not carry host source receipts.
    pub fn validate(&self, output: &mut ReviewOutputEvent) -> Result<(), String> {
        self.validate_with_control(output, &ReviewValidationControl::default())
    }

    fn validate_with_control(
        &self,
        output: &mut ReviewOutputEvent,
        control: &ReviewValidationControl,
    ) -> Result<(), String> {
        control.check()?;
        let historical = self.commit_base.is_some();
        if !self.custom && !historical && self.current_scope_changed(control)? {
            return Err(
                "review source changed after admission; no current-source verdict was published"
                    .into(),
            );
        }
        let has_locations = !self.custom && !output.findings.is_empty();
        let changes = ReviewDiffIndex::new(if has_locations { &self.diff } else { "" }, control)?;
        let staged_changes = self.staged_diff.as_deref().filter(|_| has_locations)
            .map(|diff| ReviewDiffIndex::new(diff, control))
            .transpose()?;
        // One defined source snapshot per (side/revision, path) in this call.
        // Keep only its empty/line-count facts, not every acquired file body.
        let mut snapshots = HashMap::<(Option<String>, String), (bool, usize)>::new();
        let mut source_lines = |path: &Path, name: &str, revision: Option<&str>| -> Result<(bool, usize), String> {
            control.check()?;
            let key = (revision.map(str::to_owned), name.to_owned());
            if let Some(snapshot) = snapshots.get(&key) {
                return Ok(*snapshot);
            }
            let contents = if let Some(revision) = revision {
                let output = self.read_validation_git(&["show", &format!("{revision}:{name}")], control)?;
                if !output.status.success() {
                    return Err(format!(
                        "Git review location read failed: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }
                String::from_utf8(output.stdout).map_err(|error| error.to_string())?
            } else {
                // Read only returned locations, never walk the repository.
                let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
                if !metadata.is_file() || metadata.len() > 8 * 1024 * 1024 {
                    return Err("review location is not a supported regular source file".into());
                }
                let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
                if !file.metadata().map_err(|error| error.to_string())?.is_file() {
                    return Err("review source was replaced by a nonregular file".into());
                }
                let mut file = file.take(8 * 1024 * 1024 + 1);
                let mut contents = Vec::new();
                let mut chunk = [0; 16 * 1024];
                loop {
                    control.check()?;
                    match file.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(count) => contents.extend_from_slice(&chunk[..count]),
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => return Err(error.to_string()),
                    }
                }
                if contents.len() > 8 * 1024 * 1024 {
                    return Err("review source exceeds 8 MiB".into());
                }
                String::from_utf8(contents).map_err(|error| error.to_string())?
            };
            control.check()?;
            let snapshot = (contents.is_empty(), contents.lines().count());
            snapshots.insert(key, snapshot);
            Ok(snapshot)
        };
        for finding in &mut output.findings {
            control.check()?;
            if self.custom {
                // Custom prompts may embed source from outside the checkout.
                // With no host-derived scope, never invent validation receipts.
                continue;
            }
            let path = &finding.code_location.absolute_file_path;
            let relative = path
                .strip_prefix(&self.root)
                .or_else(|error| {
                    #[cfg(windows)]
                    {
                        if !path.is_absolute()
                            || path.components().any(|part| part == Component::ParentDir)
                        {
                            return Err(error);
                        }
                        // Accept a differently spelled workspace only when
                        // the filesystem confirms the same existing root.
                        let prefix = path
                            .components()
                            .take(self.root.components().count())
                            .collect::<PathBuf>();
                        if let (Ok(normalized_prefix), Ok(normalized_root)) = (
                            codex_utils_absolute_path::normalize_for_path_comparison(&prefix),
                            codex_utils_absolute_path::normalize_for_path_comparison(&self.root),
                        ) && normalized_prefix == normalized_root
                        {
                            return path.strip_prefix(prefix);
                        }
                    }
                    Err(error)
                })
                .map_err(|_| "review location is outside the requested workspace")?;
            if relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err("review location contains non-canonical path components".into());
            }
            let name = relative
                .to_str()
                .ok_or("review path is not UTF-8")?
                .replace('\\', "/");
            let range = &finding.code_location.line_range;
            let (mut deleted, mut changed) = changes.changed_ranges(&name)?;
            let overlaps = |changed: &[(u32, u32)]| changed.iter()
                .any(|(start, end)| range.start <= *end && range.end >= *start);
            let mut staged = false;
            if !overlaps(changed) && let Some(diff) = &staged_changes {
                (deleted, changed) = diff.changed_ranges(&name)?;
                staged = overlaps(changed);
            }
            let untracked = self.untracked.contains(&name);
            if !self.custom
                && !untracked
                && !overlaps(changed)
            {
                return Err(format!(
                    "review location does not overlap the requested change: {name}"
                ));
            }
            let revision = if deleted {
                let revision = if let Some(base) = &self.commit_base {
                    base.clone()
                } else if self.staged_diff.is_some() {
                    self.head.clone().unwrap_or_default()
                } else {
                    self.comparison
                        .last()
                        .cloned()
                        .ok_or("missing review base")?
                };
                finding.body = format!(
                    "Base-side location at {revision} (not current workspace lines). {}",
                    finding.body
                );
                Some(revision)
            } else if staged {
                finding.body = format!("Index-side location (staged source, not workspace lines). {}", finding.body);
                Some(String::new())
            } else if historical {
                Some(self.comparison.last().ok_or("missing review commit")?.clone())
            } else {
                None
            };
            let (empty, mut lines) = source_lines(path, &name, revision.as_deref())?;
            // A retained file can become empty through deletions alone. With
            // no surviving line, line 1 explicitly refers to its removed base.
            let empty_base = self.commit_base.as_deref().or(self.head.as_deref());
            if empty && range.start == 1 && range.end == 1
                && !untracked && let Some(base) = empty_base {
                (_, lines) = source_lines(path, &name, Some(base))?;
                finding.body = format!("Base-side location at {base} (file is now empty). {}", finding.body);
            }
            if range.end as usize > lines {
                return Err(format!("review location is beyond source EOF: {name}"));
            }
        }
        control.check()?;
        if self.custom {
            output.overall_explanation = format!(
                "Source validation: unverified custom scope; locations and freshness are not established by the host.\n\n{}",
                output.overall_explanation
            );
            return Ok(());
        }
        if historical {
            let revision = self.comparison.last().ok_or("missing review commit")?;
            output.overall_explanation = format!(
                "Source validation: unverified supporting evidence; locations checked against immutable commit {revision}, not current workspace lines.\n\n{}",
                output.overall_explanation,
            );
            return Ok(());
        }
        let head = self.head.as_deref().unwrap_or("unknown");
        output.overall_explanation = format!(
            "Source validation: unverified supporting evidence; workspace {}, admission HEAD {head}. This is not a current-source or repository-wide all-clear.\n\n{}",
            self.root.display(),
            output.overall_explanation,
        );
        Ok(())
    }

    fn current_scope_changed(&self, control: &ReviewValidationControl) -> Result<bool, String> {
        if self.read_validation_head(control)? != self.head
            || Self::read_diff(
                &self.root,
                &self.comparison,
                /*worktree*/ true,
                &control.start_git()?,
            )? != self.diff
        {
            return Ok(true);
        }
        let Some(staged_diff) = &self.staged_diff else {
            return Ok(false);
        };
        Ok(Self::read_diff(
            &self.root,
            &["diff".into(), "--cached".into()],
            /*worktree*/ false,
            &control.start_git()?,
        )? != *staged_diff
            || Self::read_untracked(&self.root, &control.start_git()?)? != self.untracked)
    }

    fn read_validation_head(
        &self,
        control: &ReviewValidationControl,
    ) -> Result<Option<String>, String> {
        let output = self.read_validation_git(&["rev-parse", "--verify", "--quiet", "HEAD"], control)?;
        if output.status.success() {
            return String::from_utf8(output.stdout)
                .map(|head| Some(head.trim().to_owned()))
                .map_err(|error| error.to_string());
        }
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        Err(format!(
            "Git review HEAD lookup failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }

    fn read_validation_git(
        &self,
        args: &[&str],
        control: &ReviewValidationControl,
    ) -> Result<std::process::Output, String> {
        // Match admission's immutable and repository-trust boundaries for
        // supporting blob reads, and preserve cancellation and exact bytes.
        read_git_command(&self.root, args, MAX_GIT_BYTES, &control.start_git()?)
    }
}

type ReviewLineRange = (u32, u32);
type ChangedReviewRanges = Result<(bool, Vec<ReviewLineRange>), String>;

#[derive(Default)]
struct ReviewDiffIndex {
    files: HashMap<String, ChangedReviewRanges>,
    header_error: Option<String>,
}

impl ReviewDiffIndex {
    fn new(diff: &str, control: &ReviewValidationControl) -> Result<Self, String> {
        let mut index = Self::default();
        let mut name = None;
        let mut deleted = false;
        // File labels precede a file's first hunk. Inside hunks, `--- ` and
        // `+++ ` prefixes are removed/added source lines, not labels.
        let mut in_header = false;
        let mut old_name = String::new();
        let mut ranges = Ok(Vec::new());
        for (i, line) in diff.lines().enumerate() {
            if i % 256 == 0 {
                control.check()?;
            }
            if line.starts_with("diff --git ") {
                index.record(name.take(), deleted, std::mem::replace(&mut ranges, Ok(Vec::new())));
                deleted = false;
                in_header = true;
            }
            if line.starts_with("@@ ") {
                in_header = false;
            }
            if in_header && let Some(path) = line.strip_prefix("--- ") {
                match decode_diff_path(path) {
                    Ok(path) => old_name = path,
                    Err(error) => { index.header_error = Some(error); break; }
                }
            }
            if in_header && let Some(path) = line.strip_prefix("+++ ") {
                let new_name = match decode_diff_path(path) {
                    Ok(path) => path,
                    Err(error) => { index.header_error = Some(error); break; }
                };
                deleted = new_name == "/dev/null";
                name = if deleted {
                    old_name.strip_prefix("a/")
                } else {
                    new_name.strip_prefix("b/")
                }.map(str::to_owned);
            }
            if name.is_some() && line.starts_with("@@ ")
                && let Ok(current) = &mut ranges
            {
                match Self::hunk_range(line, deleted) {
                    Ok(range) => current.push(range),
                    Err(error) => ranges = Err(error),
                }
            }
        }
        index.record(name, deleted, ranges);
        Ok(index)
    }

    fn record(&mut self, name: Option<String>, deleted: bool, ranges: Result<Vec<(u32, u32)>, String>) {
        let Some(name) = name else { return; };
        // The previous parser stopped after the first range-bearing file for
        // this path. A header-only entry can still be superseded by a later one.
        if self.files.get(&name).is_none_or(|entry| matches!(entry, Ok((_, ranges)) if ranges.is_empty())) {
            self.files.insert(name, ranges.map(|ranges| (deleted, ranges)));
        }
    }

    fn changed_ranges(&self, name: &str) -> Result<(bool, &[ReviewLineRange]), String> {
        match self.files.get(name) {
            Some(Err(error)) => Err(error.clone()),
            Some(Ok((deleted, ranges))) if !ranges.is_empty() || self.header_error.is_none() => {
                Ok((*deleted, ranges))
            }
            _ => match &self.header_error {
                Some(error) => Err(error.clone()),
                None => Ok((false, &[])),
            },
        }
    }

    fn hunk_range(line: &str, deleted: bool) -> Result<(u32, u32), String> {
        let marker = if deleted { '-' } else { '+' };
        let field = line.split_whitespace().find(|field| field.starts_with(marker))
            .ok_or("invalid review diff hunk")?;
        let (start, count) = field[1..].split_once(',').unwrap_or((&field[1..], "1"));
        let start: u32 = start.parse().map_err(|_| "invalid review hunk start")?;
        let count: u32 = count.parse().map_err(|_| "invalid review hunk count")?;
        if count > 0 {
            Ok((start, start.checked_add(count - 1).ok_or("review hunk overflow")?))
        } else {
            // Anchor a deletion-only hunk on the preceding surviving line,
            // or line 1 for a beginning/whole-file deletion.
            Ok((start.max(1), start.max(1)))
        }
    }
}

fn decode_diff_path(path: &str) -> Result<String, String> {
    // Git ends a ---/+++ label that contains a space with one TAB; raw TABs
    // inside a name are always C-quoted.
    let path = path.strip_suffix('\t').unwrap_or(path);
    if path.len() >= 2 && path.starts_with('"') && path.ends_with('"') {
        let bytes = crate::unescape_c_bytes(&path[1..path.len() - 1]);
        String::from_utf8(bytes).map_err(|_| "review diff path is not UTF-8".into())
    } else {
        Ok(path.to_string())
    }
}

