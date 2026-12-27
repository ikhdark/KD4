//! Owns reading `git log -L` for committed line spans.

use std::path::Path;

use super::HistoryCommit;
use crate::operations::GitCommandControl;
use crate::operations::read::read_git_lossy;
use crate::revision::valid_oid;

const MAX_COMMITS: usize = 20;
const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
const FIELD: char = '\u{1f}';

pub(super) struct LineSpan {
    pub(super) path: String,
    pub(super) start: usize,
    pub(super) end: usize,
}

pub(super) struct LineLog {
    pub(super) commits: Vec<HistoryCommit>,
    pub(super) complete: bool,
}

/// Newest first. Renames are followed; user settings that change the output are neutralized.
pub(super) fn read(
    root: &Path,
    commit: &str,
    spans: &[LineSpan],
    control: &GitCommandControl,
) -> Result<LineLog, String> {
    let count = format!("--max-count={}", MAX_COMMITS + 1);
    let ranges = spans
        .iter()
        .map(|span| format!("-L{},{}:{}", span.start, span.end, span.path))
        .collect::<Vec<_>>();
    let mut args = vec![
        "log", "-M", "--no-color", "--no-decorate", "--no-show-signature", "--no-notes",
        "--no-ext-diff", "--no-textconv", "--encoding=UTF-8", "--src-prefix=a/", "--dst-prefix=b/",
        "--format=%x00%H%x1f%cs%x1f%s", &count,
    ];
    args.extend(ranges.iter().map(String::as_str));
    args.extend([commit, "--"]);
    let output = read_git_lossy(root, &args, MAX_LOG_BYTES, control)?;
    let mut commits = Vec::<HistoryCommit>::new();
    for record in output.split('\0').skip(1) {
        let (header, patch) = record.split_once('\n').unwrap_or((record, ""));
        let mut fields = header.splitn(3, FIELD);
        let (Some(oid), Some(date), Some(subject)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err("invalid Git line history record".into());
        };
        if !valid_oid(oid) {
            return Err("invalid Git line history commit".into());
        }
        let hunks = hunks(patch);
        commits.push(HistoryCommit {
            commit_oid: oid.to_string(),
            date: date.to_string(),
            subject: subject.to_string(),
            hunk_bytes: hunks.len(),
            hunks: Some(hunks),
        });
    }
    let complete = commits.len() <= MAX_COMMITS;
    commits.truncate(MAX_COMMITS);
    Ok(LineLog { commits, complete })
}

/// The patch without the lines that repeat what `---` and `+++` say.
fn hunks(patch: &str) -> String {
    patch
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("diff --git ") && !line.starts_with("index ") && *line != "\n")
        .collect()
}
