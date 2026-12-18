//! Validate review findings against the captured scope and reject source drift.

use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::protocol::ReviewOutputEvent;

use super::MAX_GIT_BYTES;
use super::ReviewSourceScope;
use super::UntrackedReviewSource;
use crate::historical::read_git_command;
use crate::operations::GitCommandControl;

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
pub(super) struct ReviewValidationControl(Mutex<ReviewValidationState>);

impl ReviewValidationControl {
    pub(super) fn start_git(&self) -> Result<GitCommandControl, String> {
        let mut state = self.0.lock().map_err(|error| error.to_string())?;
        if matches!(*state, ReviewValidationState::Cancelled) {
            return Err("review source validation cancelled".into());
        }
        let control = GitCommandControl::new();
        *state = ReviewValidationState::Git(control.clone());
        Ok(control)
    }

    pub(super) fn check(&self) -> Result<(), String> {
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
        let changes = ReviewDiffIndex::new(if has_locations { &self.diff } else { &[] }, control)?;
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
                        crate::historical::git_diagnostic(&output.stderr)
                    ));
                }
                String::from_utf8(output.stdout).map_err(|error| error.to_string())?
            } else {
                // Read only returned locations, never walk the repository.
                let file = codex_file_system::open_regular_file_no_follow(path)
                    .map_err(|error| error.to_string())?;
                if file.metadata().map_err(|error| error.to_string())?.len() > 8 * 1024 * 1024 {
                    return Err("review source exceeds 8 MiB".into());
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
            let name = relative.to_str().ok_or("review path is not UTF-8")?;
            #[cfg(windows)]
            let name = name.replace('\\', "/");
            #[cfg(windows)]
            let name = name.as_str();
            let range = &finding.code_location.line_range;
            if range.start == 0 || range.start > range.end {
                return Err(format!("review location must use ordered, one-based lines: {name}"));
            }
            let mut side = changes.changed_side(name, range.start, range.end)?;
            let mut staged = false;
            if side.is_none() && let Some(diff) = &staged_changes {
                side = diff.changed_side(name, range.start, range.end)?;
                staged = side.is_some();
            }
            let untracked = self.untracked.get(name);
            if untracked.is_none() && side.is_none() {
                return Err(format!(
                    "review location does not overlap the requested change: {name}"
                ));
            }
            let deleted = side == Some(ReviewDiffSide::Removed);
            let base = self
                .commit_base
                .as_deref()
                .or_else(|| self.comparison.get(1).map(String::as_str))
                // In an unborn uncommitted review, plain git diff compares
                // the worktree to the index. The staged diff compares to
                // the empty tree, which cannot supply a removed source.
                .or_else(|| (!staged && self.staged_diff.is_some()).then_some(""));
            let revision = if deleted {
                let base = base.ok_or("missing review base for removed source")?;
                finding.body = if base.is_empty() {
                    format!("Index-side location (removed from the workspace). {}", finding.body)
                } else {
                    format!(
                        "Base-side location at {base} (not current workspace lines). {}",
                        finding.body
                    )
                };
                Some(base)
            } else if staged {
                finding.body = format!("Index-side location (staged source, not workspace lines). {}", finding.body);
                Some("")
            } else if historical {
                Some(self.comparison_revision().ok_or("missing review commit")?)
            } else {
                None
            };
            let (empty, mut lines) = if revision.is_none() {
                match untracked {
                    Some(UntrackedReviewSource::Regular { lines: Some(lines), .. }) => (*lines == 0, *lines),
                    Some(_) => return Err("review location is not a supported regular UTF-8 source file".into()),
                    None => source_lines(path, name, None)?,
                }
            } else {
                source_lines(path, name, revision)?
            };
            // A retained file can become empty through deletions alone. With
            // no surviving line, line 1 explicitly refers to its removed base.
            if !deleted && empty && range.start == 1 && range.end == 1
                && untracked.is_none() && let Some(base) = base {
                (_, lines) = source_lines(path, name, Some(base))?;
                finding.body = if base.is_empty() {
                    format!("Index-side location (workspace file is now empty). {}", finding.body)
                } else {
                    format!("Base-side location at {base} (file is now empty). {}", finding.body)
                };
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
            || Self::read_untracked(&self.root, Some(control))? != self.untracked)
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
            crate::historical::git_diagnostic(&output.stderr)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewDiffSide {
    Present,
    Removed,
}

struct ReviewDiffBlock {
    side: ReviewDiffSide,
    regular: bool,
    ranges: Result<Vec<ReviewLineRange>, String>,
}

impl Default for ReviewDiffBlock {
    fn default() -> Self {
        Self {
            side: ReviewDiffSide::Present,
            regular: true,
            ranges: Ok(Vec::new()),
        }
    }
}

#[derive(Default)]
struct ReviewDiffIndex {
    files: HashMap<String, Vec<ReviewDiffBlock>>,
}

impl ReviewDiffIndex {
    fn new(diff: &[u8], control: &ReviewValidationControl) -> Result<Self, String> {
        let mut index = Self::default();
        let mut name = None;
        let mut block = ReviewDiffBlock::default();
        // Only patch structure needs decoding. Hunk payloads and suffixes
        // can contain arbitrary bytes and must not poison other files.
        let mut in_header = false;
        let mut old_name = None;
        for (i, line) in diff.split(|&byte| byte == b'\n').enumerate() {
            if i % 256 == 0 {
                control.check()?;
            }
            if let Some(labels) = line.strip_prefix(b"diff --git ") {
                index.record(name.take(), std::mem::take(&mut block));
                name = diff_header_name(labels);
                old_name = None;
                in_header = true;
                continue;
            }
            if line.starts_with(b"@@ ") {
                in_header = false;
                if name.is_some() && let Ok(ranges) = &mut block.ranges {
                    match Self::hunk_range(line, block.side) {
                        Ok(range) => ranges.push(range),
                        Err(error) => block.ranges = Err(error),
                    }
                }
            } else if in_header {
                if let Some(mode) = line.strip_prefix(b"deleted file mode ") {
                    block.side = ReviewDiffSide::Removed;
                    block.regular = matches!(mode, b"100644" | b"100755");
                } else if let Some(mode) = line.strip_prefix(b"new file mode ") {
                    block.regular = matches!(mode, b"100644" | b"100755");
                } else if let Some(path) = line.strip_prefix(b"--- ") {
                    old_name = decode_diff_path(path);
                } else if let Some(path) = line.strip_prefix(b"+++ ") {
                    // A byte-only path cannot be a UTF-8 finding location.
                    // Do not retarget it or reject otherwise valid paths.
                    if path == b"/dev/null" {
                        block.side = ReviewDiffSide::Removed;
                        name = old_name
                            .as_deref()
                            .and_then(|path| path.strip_prefix("a/"))
                            .map(str::to_owned);
                    } else {
                        name = decode_diff_path(path)
                            .and_then(|path| path.strip_prefix("b/").map(str::to_owned));
                    }
                }
            }
        }
        index.record(name, block);
        Ok(index)
    }

    fn record(&mut self, name: Option<String>, block: ReviewDiffBlock) {
        if let Some(name) = name {
            self.files.entry(name).or_default().push(block);
        }
    }

    fn changed_side(
        &self,
        name: &str,
        start: u32,
        end: u32,
    ) -> Result<Option<ReviewDiffSide>, String> {
        let Some(blocks) = self.files.get(name) else {
            return Ok(None);
        };
        // Git emits a removal and an addition for a type change. Do
        // not let a symlink target masquerade as regular source, even
        // when its one-line range overlaps the regular-file side.
        let regular_only = blocks.iter().any(|block| block.regular)
            && blocks.iter().any(|block| !block.regular);
        for side in [ReviewDiffSide::Present, ReviewDiffSide::Removed] {
            for block in blocks
                .iter()
                .filter(|block| block.side == side && (!regular_only || block.regular))
            {
                let ranges = block.ranges.as_ref().map_err(Clone::clone)?;
                if ranges.iter().any(|(first, last)| start <= *last && end >= *first) {
                    return Ok(Some(side));
                }
            }
        }
        Ok(None)
    }

    fn hunk_range(line: &[u8], side: ReviewDiffSide) -> Result<ReviewLineRange, String> {
        let (index, marker) = match side {
            ReviewDiffSide::Removed => (1, b'-'),
            ReviewDiffSide::Present => (2, b'+'),
        };
        let field = line
            .split(u8::is_ascii_whitespace)
            .nth(index)
            .and_then(|field| field.strip_prefix(&[marker]))
            .and_then(|field| std::str::from_utf8(field).ok())
            .ok_or("invalid review diff hunk")?;
        let (start, count) = field.split_once(',').unwrap_or((field, "1"));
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

/// With renames disabled the two labels have the same length and pathname.
/// This also identifies header-only blocks, such as an empty added file.
fn diff_header_name(labels: &[u8]) -> Option<String> {
    let mid = labels.len() / 2;
    if labels.get(mid) != Some(&b' ') {
        return None;
    }
    let old = decode_diff_path(&labels[..mid])?;
    let new = decode_diff_path(&labels[mid + 1..])?;
    let old = old.strip_prefix("a/")?;
    let new = new.strip_prefix("b/")?;
    (old == new).then(|| new.to_owned())
}

fn decode_diff_path(path: &[u8]) -> Option<String> {
    // Git ends a ---/+++ label that contains a space with one TAB; raw TABs
    // inside a name are always C-quoted.
    let path = std::str::from_utf8(path.strip_suffix(b"\t").unwrap_or(path)).ok()?;
    if let Some(quoted) = path.strip_prefix('"').and_then(|path| path.strip_suffix('"')) {
        String::from_utf8(crate::unescape_c_bytes(quoted)).ok()
    } else {
        Some(path.to_owned())
    }
}
