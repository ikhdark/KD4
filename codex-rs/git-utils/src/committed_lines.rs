//! Maps lines of the working tree to the lines of `HEAD` that they were.

use std::path::PathBuf;

use crate::git_path::RepositoryPlace;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::operations::read::spawn_git_read;
use crate::line_history::mapping::FileLines;

const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;

/// What the lines of a range are at `HEAD`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommittedLines {
    /// One-based and inclusive. Equal to the range for a file without changes before it.
    Lines { start: usize, end: usize },
    /// Every line is new, so no commit has touched them.
    Uncommitted,
}

/// One answer per `(path, start, end)`, in order, or nothing if a file has no committed text form.
pub async fn committed_lines(
    cwd: PathBuf,
    ranges: Vec<(String, usize, usize)>,
) -> Result<Vec<CommittedLines>, String> {
    spawn_git_read(move |control| {
        let place = RepositoryPlace::of(&cwd, control)?;
        ranges
            .iter()
            .map(|(path, start, end)| {
                let same = CommittedLines::Lines { start: *start, end: *end };
                let path = place.file(path)?;
                let unchanged = read_git_command(
                    &place.root, &["--literal-pathspecs", "diff-index", "--quiet", "HEAD", "--", &path], 1024, control,
                )?;
                if unchanged.status.success() {
                    return Ok(same);
                }
                let committed = read_git(&place.root, &["cat-file", "blob", &format!("HEAD:{path}")], MAX_FILE_BYTES, control)?;
                let working = std::fs::read(place.root.join(&path)).map_err(|error| error.to_string())?;
                let lines = FileLines::working(Some(committed.into_bytes()), working);
                if *start == 0 || end < start || *end > lines.line_count() {
                    return Err("the range is not in the working file".into());
                }
                let found = lines.segments(&path, *start, *end).into_iter().filter(|segment| segment.lines.is_some())
                    .filter_map(|segment| segment.committed).collect::<Vec<_>>();
                let first = found.iter().map(|range| range.start).min();
                let last = found.iter().map(|range| range.end).max();
                Ok(match first.zip(last) {
                    Some((start, end)) => CommittedLines::Lines { start, end },
                    None => CommittedLines::Uncommitted,
                })
            })
            .collect()
    })
    .await
}