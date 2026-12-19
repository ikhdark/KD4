//! Best-effort textual reversal hints, never patch admission or correctness proof.
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;
use similar::TextDiff;

use crate::historical::read_git;
use crate::historical::relative_git_path;
use crate::historical::resolve_read_revision;
use crate::historical::spawn_git_read;
use crate::historical::valid_oid;
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;

const MAX_CANDIDATE_PATHS: usize = 8;
const MAX_CANDIDATE_LINES: usize = 4096;
const MAX_SKIPPED_PATHS: usize = MAX_CANDIDATE_PATHS;
const MAX_SKIPPED_PATH_BYTES: usize = 4096;
const MAX_EXACT_SNAPSHOT_BYTES: usize = 256 * 1024;
const MAX_EXACT_SNAPSHOT_LINES: usize = 4096;
const EXACT_DIFF_BUDGET: Duration = Duration::from_millis(50);

pub struct ReversalCandidate {
    pub path: PathBuf,
    /// Newly introduced nonblank lines, with one-based post-edit coordinates.
    pub lines: Vec<(usize, String)>,
    /// Bounded snapshots for precise attribution; loose matching needs only lines.
    pub text: Option<(String, String)>,
}

#[derive(Serialize)]
pub struct ReversalMatch {
    pub line: usize,
    pub removed_in_commit: String,
    pub removed_line: usize,
}

#[derive(Serialize)]
pub struct HistoricalReversalWarning {
    pub kind: &'static str,
    pub advisory_only: bool,
    pub path: PathBuf,
    pub matches: Vec<ReversalMatch>,
    pub matches_omitted: usize,
}

#[derive(Serialize)]
pub struct ExactReversal {
    pub path: PathBuf,
    pub commit: String,
    pub line: usize,
}

#[derive(Default, Serialize)]
pub struct HistoricalReversalCheck {
    pub head: Option<String>,
    pub warnings: Vec<HistoricalReversalWarning>,
    pub exact: Vec<ExactReversal>,
    pub skipped: Vec<String>,
    /// Skipped paths not included in the bounded sample.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_omitted: usize,
}

fn is_zero(value: &impl PartialEq<usize>) -> bool {
    *value == 0
}

impl HistoricalReversalCheck {
    fn record_skipped(&mut self, path: &Path) {
        if self.skipped.len() < MAX_SKIPPED_PATHS
            && path.as_os_str().len() <= MAX_SKIPPED_PATH_BYTES
        {
            let path = path.to_string_lossy();
            if path.len() <= MAX_SKIPPED_PATH_BYTES {
                self.skipped.push(path.into_owned());
                return;
            }
        }
        self.skipped_omitted += 1;
    }
}

/// At most eight paths, 32 path-relevant first-parent commits within 30 days,
/// and 1 MiB of Git output per path. Callers may further restrict the wait.
/// Dropping the future cancels the existing bounded Git process owner.
pub async fn historical_reversal_warnings(
    cwd: PathBuf,
    candidates: Vec<ReversalCandidate>,
) -> Result<HistoricalReversalCheck, String> {
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let head = resolve_read_revision(&root, "HEAD", control)?;
        let mut result = HistoricalReversalCheck {
            head: Some(head.clone()),
            ..Default::default()
        };
        let mut candidates = candidates.into_iter();
        for candidate in candidates.by_ref().take(MAX_CANDIDATE_PATHS) {
            control.check().map_err(|error| error.to_string())?;
            let path = candidate
                .path
                .strip_prefix(&root)
                .ok()
                .and_then(|path| path.to_str())
                .and_then(|path| relative_git_path(path).ok());
            let Some(path) = path.filter(|_| candidate.lines.len() <= MAX_CANDIDATE_LINES) else {
                result.record_skipped(&candidate.path);
                continue;
            };
            let log = read_git(
                &root,
                &[
                    "--no-pager",
                    "--literal-pathspecs",
                    "log",
                    "--first-parent",
                    "--diff-merges=first-parent",
                    "--max-count=32",
                    "--since=30.days.ago",
                    "--format=%x1e%H",
                    "--patch",
                    "--unified=0",
                    "--full-index",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-notes",
                    "--no-show-signature",
                    &head,
                    "--",
                    &path,
                ],
                1024 * 1024,
                control,
            );
            let Ok(log) = log else {
                result.record_skipped(Path::new(&path));
                continue;
            };
            if let Some((old, new)) = candidate.text {
                result.exact.extend(
                    exact_latest_reversals(&log, &old, &new, control)
                        .into_iter()
                        .map(|(commit, line)| ExactReversal {
                            path: candidate.path.clone(),
                            commit,
                            line,
                        }),
                );
            }
            control.check().map_err(|error| error.to_string())?;
            let removed = removed_lines(&log);
            let mut matches = Vec::new();
            let mut omitted = 0;
            for (line, text) in candidate.lines {
                if let Some((commit, removed_line)) = removed.get(text.trim()) {
                    if matches.len() < 16 {
                        matches.push(ReversalMatch {
                            line,
                            removed_in_commit: commit.clone(),
                            removed_line: *removed_line,
                        });
                    } else {
                        omitted += 1;
                    }
                }
            }
            if !matches.is_empty() {
                result.warnings.push(HistoricalReversalWarning {
                    kind: "historical_reversal",
                    advisory_only: true,
                    path: candidate.path,
                    matches,
                    matches_omitted: omitted,
                });
            }
        }
        control.check().map_err(|error| error.to_string())?;
        // Count candidates beyond the history limit without walking them all
        // or converting their paths solely for output.
        let sample_room = MAX_SKIPPED_PATHS - result.skipped.len();
        result.skipped_omitted += candidates.len().saturating_sub(sample_room);
        for candidate in candidates.take(sample_room) {
            result.record_skipped(&candidate.path);
        }
        Ok(result)
    })
    .await
}

// A byte-identical block elsewhere in the file is not evidence of a
// reversal. Bind the preimage to the latest content change for this path;
// otherwise leave attribution to the existing coarse advisory.
fn exact_latest_reversals(
    log: &str,
    old: &str,
    new: &str,
    control: &GitCommandControl,
) -> Vec<(String, usize)> {
    if control.check().is_err()
        || old.len().saturating_add(new.len()) > MAX_EXACT_SNAPSHOT_BYTES
        || !snapshot_lines_fit(old)
        || !snapshot_lines_fit(new)
    {
        return Vec::new();
    }
    let mut commit = "";
    let mut content_commit = "";
    let mut start = None;
    let mut before = String::new();
    let mut after = String::new();
    let mut removed = false;
    let mut inverses = BTreeMap::new();
    let mut matches = Vec::new();
    let records = log.split_inclusive('\n').chain(std::iter::once(""));
    for (record, line) in records.enumerate() {
        if record % 256 == 0 && control.check().is_err() {
            return Vec::new();
        }
        let hunk = line.strip_prefix("@@ -");
        if let Some(index) = start
            && (hunk.is_some() || !line.starts_with(['-', '+', '\\']))
        {
            if let Some((wanted_before, wanted_after, post_line)) = inverses.remove(&index)
                && before == wanted_before
                && after == wanted_after
            {
                matches.push((content_commit.to_owned(), post_line));
                if matches.len() == 16 {
                    break;
                }
            }
            start = None;
        }
        if let Some(oid) = line.strip_prefix('\u{1e}').map(str::trim_end) {
            if !content_commit.is_empty() {
                break;
            }
            commit = if valid_oid(oid) { oid } else { "" };
        } else if content_commit.is_empty()
            && !commit.is_empty()
            && let Some((_, right)) = line.strip_prefix("index ").and_then(|s| s.split_once(".."))
            && let Some(oid) = right.split_whitespace().next()
        {
            if !matches_blob(oid, old) {
                break;
            }
            content_commit = commit;
            if control.check().is_err() {
                return Vec::new();
            }
            let deadline = (Instant::now() + EXACT_DIFF_BUDGET).min(control.deadline());
            // Git hunk positions count LF records, not embedded carriage returns.
            let old_lines = old.split_inclusive('\n').collect::<Vec<_>>();
            let new_lines = new.split_inclusive('\n').collect::<Vec<_>>();
            let diff = TextDiff::configure().deadline(deadline).diff_slices(&old_lines, &new_lines);
            // Similar may approximate on timeout; never use that result as
            // evidence of an exact inverse. Loose hints can still proceed.
            if Instant::now() >= deadline || control.check().is_err() {
                return Vec::new();
            }
            for op in diff
                .ops()
                .iter()
                .filter(|op| op.tag() == similar::DiffTag::Replace)
            {
                let (mut added, mut removed) = (String::new(), String::new());
                for change in diff.iter_changes(op) {
                    match change.tag() {
                        similar::ChangeTag::Insert => added.push_str(change.value()),
                        similar::ChangeTag::Delete => removed.push_str(change.value()),
                        similar::ChangeTag::Equal => {}
                    }
                }
                inverses.insert(op.old_range().start + 1, (added, removed, op.new_range().start + 1));
            }
        } else if let Some(hunk) = hunk.filter(|_| !content_commit.is_empty()) {
            before.clear();
            after.clear();
            start = hunk
                .split_once(" +")
                .and_then(|(_, range)| range.split([',', ' ']).next())
                .and_then(|number| number.parse::<usize>().ok());
        } else if start.is_some() {
            if let Some(text) = line.strip_prefix('-') {
                before.push_str(text);
                removed = true;
            } else if let Some(text) = line.strip_prefix('+') {
                after.push_str(text);
                removed = false;
            } else if line.starts_with("\\ No newline at end of file") {
                let side = if removed { &mut before } else { &mut after };
                if side.ends_with('\n') {
                    side.pop();
                }
            }
        }
    }
    matches
}

fn snapshot_lines_fit(text: &str) -> bool {
    // Keep the conservative snapshot bound, including bare CR as well as LF and CRLF.
    let mut lines = usize::from(!text.is_empty() && !text.ends_with(['\r', '\n']));
    let mut bytes = text.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if matches!(byte, b'\r' | b'\n') {
            lines += 1;
            if lines > MAX_EXACT_SNAPSHOT_LINES {
                return false;
            }
            if byte == b'\r' && bytes.peek() == Some(&b'\n') {
                bytes.next();
            }
        }
    }
    true
}

fn matches_blob(oid: &str, text: &str) -> bool {
    use sha2::Digest;

    fn hash<D: Digest>(header: &str, text: &str) -> String {
        let mut digest = D::new();
        digest.update(header.as_bytes());
        digest.update(text.as_bytes());
        digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    let header = format!("blob {}\0", text.len());
    match oid.len() {
        40 => hash::<sha1::Sha1>(&header, text) == oid,
        64 => hash::<sha2::Sha256>(&header, text) == oid,
        _ => false,
    }
}

fn removed_lines(log: &str) -> BTreeMap<String, (String, usize)> {
    let mut removed = BTreeMap::new();
    let mut commit = "";
    let mut old_line = None;
    for line in log.lines() {
        if let Some(oid) = line.strip_prefix('\u{1e}') {
            commit = if valid_oid(oid) { oid } else { "" };
            old_line = None;
        } else if line.starts_with("diff --git ") {
            old_line = None;
        } else if let Some(header) = line.strip_prefix("@@ -") {
            old_line = header
                .split([',', ' '])
                .next()
                .and_then(|n| n.parse::<usize>().ok());
        } else if let Some(number) = old_line {
            // Inside a hunk, even ---/+++ are source lines, not file headers.
            if let Some(text) = line.strip_prefix('-') {
                let text = text.trim();
                if !commit.is_empty() && text.chars().any(char::is_alphanumeric) {
                    removed
                        .entry(text.to_owned())
                        .or_insert_with(|| (commit.to_owned(), number));
                }
                old_line = number.checked_add(1);
            } else if line.starts_with(' ') {
                old_line = number.checked_add(1);
            } else if !line.starts_with(['+', '\\']) {
                old_line = None;
            }
        }
    }
    removed
}
