//! Owns the batched line-history answer: which commits touched each requested line range.

mod line_log;
pub(crate) mod mapping;
mod moved_text;

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::git_path::RepositoryPlace;
use crate::operations::GitCommandControl;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::operations::read::git_diagnostic;
use crate::operations::read::spawn_git_read;
use crate::revision::resolve_read_revision;
use crate::revision::valid_oid;
use crate::working_file::read_working_file;
use crate::working_file::require_owned_untracked_path;
use line_log::LineSpan;
use mapping::FileLines;
use mapping::LineRange;
use mapping::LineSegment;
pub use mapping::SegmentKind;

pub const MAX_HISTORY_RANGES: usize = 64;
/// Commits whose hunks one call may ask for by hash.
pub const MAX_HISTORY_COMMITS: usize = 64;
/// Hunk text of one call; a caller can only ask for less.
pub const MAX_HISTORY_PATCH_BYTES: usize = 128 * 1024;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const PARALLEL_ROWS: usize = 4;
/// Rows stop this long before the operation deadline, so that finished rows are still delivered.
const ROW_DEADLINE_MARGIN: Duration = Duration::from_secs(4);

/// The commit whose lines the working tree is compared with.
const BASELINE_REVISION: &str = "HEAD";
const NOT_A_REGULAR_FILE: &str = "line history requires a regular file, not a tree, symlink or submodule";
const ATTRIBUTES_PREVENT_ATTRIBUTION: &str = "line history is unavailable for files with filter, working-tree-encoding or ident attributes";
const RANGE_FORM: &str = "a range needs one-based inclusive lines with start <= end";
const NUL_BYTES: &str = "line history requires text without NUL bytes";
const FILE_TOO_LARGE: &str = "line history exceeds the 8 MiB file limit";
const INVALID_TREE_ENTRY: &str = "invalid Git tree entry";
const PAST_END: &str = "the range ends after the last line; line_count is the length of the numbered text";
const NOT_AT_COMMIT: &str = "the file exists neither in the working tree nor at the resolved commit";
const NO_COMMITS: &str = "Git returned no history for the committed line spans";
const SEARCH_STOPPED: &str = "the moved-text search was incomplete; some committed origins may be missing";
const COMMIT_FORM: &str = "commits needs at most 64 full commit hashes, as returned in commit_oid";
const DELETED_FILE: &str = "the file is deleted in the working tree; lines are counted at the resolved commit";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRange {
    pub path: String,
    pub start: usize,
    pub end: usize,
}

pub struct LineHistoryRequest {
    pub ranges: Vec<HistoryRange>,
    /// Only these commits get hunk text; empty means every commit.
    pub commits: Vec<String>,
    pub max_patch_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineHistoryStatus {
    /// `commits` lists what touched the committed lines behind the range.
    History,
    /// No line of the range exists at the resolved commit.
    WorkingTreeOnly,
    RangePastEnd,
    PathNotFound,
    InvalidRequest,
    Unavailable,
}

impl LineHistoryStatus {
    pub const ALL: [Self; 6] = [
        Self::History,
        Self::WorkingTreeOnly,
        Self::RangePastEnd,
        Self::PathNotFound,
        Self::InvalidRequest,
        Self::Unavailable,
    ];
}

#[derive(Serialize)]
pub struct HistoryCommit {
    pub commit_oid: String,
    pub date: String,
    pub subject: String,
    /// Absent when the hunks did not fit the byte budget or the caller chose other commits;
    /// `hunk_bytes` is their size. Never a clipped diff.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hunks: Option<String>,
    pub hunk_bytes: usize,
}

impl HistoryCommit {
    fn is(&self, oid: &str) -> bool {
        self.commit_oid.eq_ignore_ascii_case(oid)
    }
}

#[derive(Serialize)]
pub struct LineHistoryRow {
    pub path: String,
    pub start: usize,
    pub end: usize,
    pub status: LineHistoryStatus,
    /// Whether the path is a file at the resolved commit. Absent when not determined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_count: Option<usize>,
    pub segments: Vec<LineSegment>,
    pub commits: Vec<HistoryCommit>,
    /// False if the range could not be answered, move lookup was incomplete or commits were omitted.
    pub commits_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Serialize)]
pub struct LineHistoryResult {
    pub repository_root: Option<PathBuf>,
    pub commit_oid: Option<String>,
    /// True when Git's local history is cut off, so the oldest commits may not be origins.
    pub shallow: bool,
    /// All requested ranges answered within the move heuristic, with no known history gaps.
    /// Optional hunk text is budgeted independently.
    pub history_complete: bool,
    pub rows: Vec<LineHistoryRow>,
    /// Commits the caller chose that no row lists, so their hunks are not in this answer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commits_not_found: Vec<String>,
    pub unavailable_reason: Option<String>,
}

/// One answer per requested range. A new file, an uncommitted line or a bad range is an
/// answer of its row and never fails the others.
pub async fn line_history(
    cwd: PathBuf,
    request: LineHistoryRequest,
) -> Result<LineHistoryResult, String> {
    if request.ranges.is_empty() || request.ranges.len() > MAX_HISTORY_RANGES {
        return Err(format!("line history requires 1-{MAX_HISTORY_RANGES} ranges"));
    }
    if request.commits.len() > MAX_HISTORY_COMMITS || !request.commits.iter().all(|oid| valid_oid(oid)) {
        return Err(COMMIT_FORM.into());
    }
    spawn_git_read(move |control| {
        let mut result = LineHistoryResult {
            repository_root: None,
            commit_oid: None,
            shallow: false,
            history_complete: false,
            rows: Vec::new(),
            commits_not_found: Vec::new(),
            unavailable_reason: None,
        };
        if let Err(error) = capture(&cwd, request, &mut result, control) {
            result.rows.clear();
            result.unavailable_reason = Some(error);
        }
        Ok(result)
    })
    .await
}

struct Baseline {
    place: RepositoryPlace,
    commit: String,
    /// Regular files at the commit by path; None for another kind of entry.
    entries: BTreeMap<String, Option<String>>,
    /// Paths whose working bytes differ from the committed form by a conversion.
    converted: Vec<String>,
    control: GitCommandControl,
}

fn capture(
    cwd: &Path,
    request: LineHistoryRequest,
    result: &mut LineHistoryResult,
    control: &GitCommandControl,
) -> Result<(), String> {
    let LineHistoryRequest { ranges, commits: mut chosen, max_patch_bytes } = request;
    let place = RepositoryPlace::of(cwd, control)?;
    let root = &place.root;
    result.repository_root = Some(root.clone());
    let commit = resolve_read_revision(root, BASELINE_REVISION, control)?;
    result.commit_oid = Some(commit.clone());
    result.shallow =
        read_git(root, &["rev-parse", "--is-shallow-repository"], 1024, control)?.trim() == "true";
    let mut paths = ranges
        .iter()
        .filter_map(|range| place.file(&range.path).ok())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();
    let baseline = Baseline {
        entries: baseline_entries(root, &commit, &paths, control)?,
        converted: converted_paths(root, &paths, control)?,
        control: control.ending_before(ROW_DEADLINE_MARGIN),
        place,
        commit,
    };
    let files = paths
        .iter()
        .map(|path| (path.as_str(), OnceLock::new()))
        .collect::<BTreeMap<_, _>>();
    let slots = ranges.iter().map(|_| OnceLock::new()).collect::<Vec<_>>();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL_ROWS.min(ranges.len()) {
            scope.spawn(|| {
                while let Some((range, slot)) = {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    ranges.get(index).zip(slots.get(index))
                } {
                    let _ = slot.set(baseline.row(range, &files));
                }
            });
        }
    });
    result.rows = slots.into_iter().filter_map(OnceLock::into_inner).collect();
    if result.rows.len() != ranges.len() {
        return Err("line history did not answer every range".into());
    }
    result.history_complete = !result.shallow && result.rows.iter().all(|row| row.commits_complete);
    fit_hunks(&mut result.rows, &chosen, max_patch_bytes);
    chosen.retain(|oid| !result.rows.iter().flat_map(|row| &row.commits).any(|commit| commit.is(oid)));
    result.commits_not_found = chosen;
    Ok(())
}

fn baseline_entries(
    root: &Path,
    commit: &str,
    paths: &[String],
    control: &GitCommandControl,
) -> Result<BTreeMap<String, Option<String>>, String> {
    let mut entries = BTreeMap::new();
    if paths.is_empty() {
        return Ok(entries);
    }
    let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", commit, "--"];
    args.extend(paths.iter().map(String::as_str));
    for entry in read_git(root, &args, MAX_METADATA_BYTES, control)?.split_terminator('\0') {
        let (header, name) = entry.split_once('\t').ok_or(INVALID_TREE_ENTRY)?;
        let fields = header.split(' ').collect::<Vec<_>>();
        let &[mode, kind, oid] = fields.as_slice() else {
            return Err(INVALID_TREE_ENTRY.into());
        };
        let regular = matches!(mode, "100644" | "100755") && kind == "blob" && valid_oid(oid);
        entries.insert(name.to_string(), regular.then(|| oid.to_string()));
    }
    Ok(entries)
}

fn converted_paths(
    root: &Path,
    paths: &[String],
    control: &GitCommandControl,
) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["check-attr", "-z", "filter", "working-tree-encoding", "ident", "--"];
    args.extend(paths.iter().map(String::as_str));
    let attributes = read_git(root, &args, MAX_METADATA_BYTES, control)?;
    let fields = attributes.split_terminator('\0').collect::<Vec<_>>();
    Ok(fields
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|[_, _, value]| !matches!(*value, "unspecified" | "unset"))
        .map(|[path, _, _]| (*path).to_string())
        .collect())
}

type FileSlots<'a> = BTreeMap<&'a str, OnceLock<Result<FileLines, (LineHistoryStatus, String)>>>;

impl Baseline {
    fn row(&self, range: &HistoryRange, files: &FileSlots<'_>) -> LineHistoryRow {
        let mut row = LineHistoryRow {
            path: range.path.clone(),
            start: range.start,
            end: range.end,
            status: LineHistoryStatus::Unavailable,
            tracked: None,
            line_count: None,
            segments: Vec::new(),
            commits: Vec::new(),
            commits_complete: false,
            reason: None,
        };
        if let Err((status, reason)) = self.answer(&mut row, files) {
            row.status = status;
            row.reason = Some(reason);
        }
        row
    }

    fn answer(
        &self,
        row: &mut LineHistoryRow,
        files: &FileSlots<'_>,
    ) -> Result<(), (LineHistoryStatus, String)> {
        let unavailable = |reason: String| (LineHistoryStatus::Unavailable, reason);
        let path = self
            .place
            .file(&row.path)
            .map_err(|reason| (LineHistoryStatus::InvalidRequest, reason))?;
        row.tracked = Some(self.entries.contains_key(&path));
        let file = files
            .get(path.as_str())
            .ok_or_else(|| unavailable(NOT_AT_COMMIT.into()))?
            .get_or_init(|| self.file_lines(&path))
            .as_ref()
            .map_err(Clone::clone)?;
        let line_count = file.line_count();
        row.line_count = Some(line_count);
        if row.start == 0 || row.end < row.start {
            return Err((LineHistoryStatus::InvalidRequest, RANGE_FORM.into()));
        }
        if row.end > line_count {
            return Err((LineHistoryStatus::RangePastEnd, PAST_END.into()));
        }
        row.reason = file.deleted().then(|| DELETED_FILE.into());
        row.segments = file.segments(&path, row.start, row.end);
        let moves_complete = self.trace_moved_text(file, &mut row.segments).map_err(unavailable)?;
        let spans = committed_spans(&row.segments);
        if !moves_complete {
            if spans.is_empty() {
                return Err(unavailable(SEARCH_STOPPED.into()));
            }
            row.reason = Some(SEARCH_STOPPED.into());
        }
        if spans.is_empty() {
            row.status = LineHistoryStatus::WorkingTreeOnly;
            row.commits_complete = true;
            return Ok(());
        }
        let log = line_log::read(&self.place.root, &self.commit, &spans, &self.control)
            .map_err(unavailable)?;
        if log.commits.is_empty() {
            return Err(unavailable(NO_COMMITS.into()));
        }
        row.status = LineHistoryStatus::History;
        row.commits = log.commits;
        row.commits_complete = moves_complete && log.complete;
        Ok(())
    }

    fn file_lines(&self, path: &str) -> Result<FileLines, (LineHistoryStatus, String)> {
        let unavailable = |reason: String| (LineHistoryStatus::Unavailable, reason);
        let committed = match self.entries.get(path) {
            Some(Some(oid)) => Some(self.blob(oid).map_err(unavailable)?),
            Some(None) => return Err(unavailable(NOT_A_REGULAR_FILE.into())),
            None => None,
        };
        let working = self.working_bytes(path, committed.is_some()).map_err(unavailable)?;
        match (committed, working) {
            (None, None) => Err((LineHistoryStatus::PathNotFound, NOT_AT_COMMIT.into())),
            (Some(committed), None) => Ok(FileLines::deleted_file(committed)),
            (committed, Some(working)) => Ok(FileLines::working(committed, working)),
        }
    }

    /// The working file, or None when the path does not exist.
    fn working_bytes(&self, path: &str, tracked: bool) -> Result<Option<Vec<u8>>, String> {
        match std::fs::symlink_metadata(self.place.root.join(path)) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            _ => {}
        }
        if self.converted.iter().any(|converted| converted == path) {
            return Err(ATTRIBUTES_PREVENT_ATTRIBUTION.into());
        }
        if !tracked {
            require_owned_untracked_path(&self.place.root, path, &self.control)?;
        }
        let bytes = read_working_file(&self.place.root, path, MAX_FILE_BYTES)?
            .ok_or(FILE_TOO_LARGE)?;
        text(bytes).map(Some)
    }

    fn blob(&self, oid: &str) -> Result<Vec<u8>, String> {
        let output = read_git_command(
            &self.place.root,
            &["cat-file", "blob", oid],
            MAX_FILE_BYTES,
            &self.control,
        )?;
        if !output.status.success() {
            return Err(git_diagnostic(&output.stderr));
        }
        text(output.stdout)
    }
}

fn text(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if bytes.contains(&0) { Err(NUL_BYTES.into()) } else { Ok(bytes) }
}

/// The committed lines behind the segments, one covering span per run of the same file.
fn committed_spans(segments: &[LineSegment]) -> Vec<LineSpan> {
    let mut own: Option<LineSpan> = None;
    let mut moved = Vec::new();
    for segment in segments {
        let (Some(path), Some(LineRange { start, end })) =
            (&segment.committed_path, &segment.committed)
        else {
            continue;
        };
        if segment.kind == SegmentKind::MovedOrCopied {
            moved.push(LineSpan { path: path.clone(), start: *start, end: *end });
            continue;
        }
        match &mut own {
            Some(span) => {
                span.start = span.start.min(*start);
                span.end = span.end.max(*end);
            }
            None => own = Some(LineSpan { path: path.clone(), start: *start, end: *end }),
        }
    }
    own.into_iter().chain(moved).collect()
}

/// Share the byte budget between the rows, newest commits first, then give what is left to
/// the hunks that missed their row's share. Hunks are kept whole.
fn fit_hunks(rows: &mut [LineHistoryRow], chosen: &[String], budget: usize) {
    let rows = rows
        .iter_mut()
        .map(|row| {
            let (wanted, other) = row
                .commits
                .iter_mut()
                .partition::<Vec<_>, _>(|commit| chosen.is_empty() || chosen.iter().any(|oid| commit.is(oid)));
            other.into_iter().for_each(|commit| commit.hunks = None);
            wanted
        })
        .filter(|wanted| !wanted.is_empty())
        .collect::<Vec<_>>();
    let mut remaining = budget;
    let mut waiting = rows.len();
    let mut over = Vec::new();
    for wanted in rows {
        let mut share = remaining / waiting;
        waiting -= 1;
        for commit in wanted {
            if commit.hunk_bytes <= share {
                share -= commit.hunk_bytes;
                remaining -= commit.hunk_bytes;
            } else {
                over.push(commit);
            }
        }
    }
    for commit in over {
        if commit.hunk_bytes <= remaining {
            remaining -= commit.hunk_bytes;
        } else {
            commit.hunks = None;
        }
    }
}
