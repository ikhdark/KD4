use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

use super::CAPTURE_LIMIT;
use super::DiffComparison;
use super::DiffRequest;
use super::bounded_warnings;
#[cfg(windows)]
use super::check_inspection_argv;
use super::repository_root;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::git_path::relative_git_paths;
use crate::operations::read::spawn_git_read;
use crate::revision::valid_oid;
use crate::operations::GitCommandControl;

#[derive(Serialize)]
pub struct LiteralHistory {
    head_commit_oid: String,
    paths: Vec<String>,
    literal: String,
    commits: Vec<LiteralHistoryCommit>,
    commits_truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiteralDirection {
    Introduced,
    Removed,
    Mixed,
}

impl LiteralDirection {
    pub const ALL: [Self; 3] = [Self::Introduced, Self::Removed, Self::Mixed];
}

#[derive(Serialize)]
struct LiteralHistoryCommit {
    commit_oid: String,
    added_matching_lines: usize,
    removed_matching_lines: usize,
    direction: LiteralDirection,
}

impl DiffRequest {
    /// Observe matching text patch lines in immutable, path-limited Git history.
    pub async fn inspect_literal_history(
        self,
        cwd: PathBuf,
        literal: String,
        max_commits: usize,
    ) -> Result<LiteralHistory, String> {
        if self.comparison != DiffComparison::Revisions
            || self.base.is_some()
            || self.use_merge_base
            || self.select_after_renames
            || self.metadata_only
            || self.source_ranges.is_some()
        {
            return Err("literal history requires one revision, not a diff comparison".into());
        }
        let head = self.head.ok_or("literal history requires head")?;
        if head.trim().is_empty() || head.contains(['\0', '\r', '\n']) {
            return Err("literal history requires a nonempty commit revision".into());
        }
        if literal.is_empty() || literal.len() > 256 || literal.contains(['\0', '\r', '\n']) {
            return Err("literal history requires one line literal of 1..256 UTF-8 bytes".into());
        }
        if !(1..=100).contains(&max_commits) || !(1..=64).contains(&self.paths.len()) {
            return Err("literal history requires 1..100 commits and 1..64 literal paths".into());
        }
        let paths = relative_git_paths(&self.paths)?;
        spawn_git_read(move |control| {
            let root = repository_root(&cwd, control)?;
            capture_literal_history(&root, &head, paths, literal, max_commits, control)
        })
        .await
    }
}

fn capture_literal_history(
    root: &Path,
    head: &str,
    paths: Vec<String>,
    literal: String,
    max_commits: usize,
    control: &GitCommandControl,
) -> Result<LiteralHistory, String> {
    if read_git(root, &["rev-parse", "--is-shallow-repository"], 1024, control)?.trim() != "false" {
        return Err("literal history requires non-shallow local history".into());
    }
    // Unlike endpoint diff, do not accept Git's chosen ref on an ambiguity warning.
    let resolved = read_git_command(
        root,
        &[
            "-c",
            "core.warnAmbiguousRefs=true",
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{head}^{{commit}}"),
        ],
        4096,
        control,
    )?;
    let oid = std::str::from_utf8(&resolved.stdout)
        .map_err(|_| "literal history received an invalid commit identity")?
        .trim();
    if !resolved.status.success() || !resolved.stderr.is_empty() || !valid_oid(oid) {
        return Err(format!(
            "literal history requires an unambiguous commit revision: {}",
            bounded_warnings(&resolved.stderr)
        ));
    }

    // Git pickaxe uses POSIX ERE, not the crate's Rust regex syntax. Escape
    // operators in the single literal; ] and } are ordinary outside constructs.
    let mut git_pattern = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(ch, '\\' | '.' | '^' | '$' | '[' | '*' | '+' | '?' | '{' | '(' | ')' | '|') {
            git_pattern.push('\\');
        }
        git_pattern.push(ch);
    }
    let cap = format!("--max-count={}", max_commits + 1);
    let mut args = vec![
        "--literal-pathspecs",
        "log",
        "--no-notes",
        "--no-decorate",
        "--no-show-signature",
        "--no-color",
        "--no-relative",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--no-follow",
        "--no-merges",
        "--diff-merges=off",
        "--submodule=short",
        "--root",
        "--diff-algorithm=myers",
        "--no-indent-heuristic",
        "--inter-hunk-context=0",
        "--output-indicator-new=+",
        "--output-indicator-old=-",
        "--output-indicator-context= ",
        "--format=%x00%H%x00",
        "--unified=3",
        "--patch",
        &cap,
        "-G",
        &git_pattern,
        oid,
        "--",
    ];
    args.extend(paths.iter().map(String::as_str));
    #[cfg(windows)]
    check_inspection_argv(&args)?;
    let output = read_git_command(root, &args, CAPTURE_LIMIT, control)?;
    if !output.status.success() {
        return Err(format!(
            "literal history Git read failed: {}",
            bounded_warnings(&output.stderr)
        ));
    }

    // Patch payload itself is bytes, not necessarily valid UTF-8. Use the
    // existing regex crate's optimized literal matcher on the line body.
    let matcher = regex::bytes::Regex::new(&regex::escape(&literal))
        .map_err(|_| "literal history could not construct its byte matcher")?;
    let mut records = output.stdout.as_slice();
    let mut commits = Vec::new();
    while !records.is_empty() {
        let record = records.strip_prefix(b"\0").ok_or("invalid literal history envelope")?;
        let mut fields = record.splitn(2, |byte| *byte == b'\0');
        let commit = fields.next().ok_or("missing literal history OID")?;
        let commit_oid = std::str::from_utf8(commit).map_err(|_| "invalid literal history OID")?;
        let body = fields.next().ok_or("incomplete literal history patch")?;
        // Hunk lines carry an output indicator, even when their payload starts
        // with NUL. Only a NUL at the beginning of a line starts a new record.
        let end = if body.first() == Some(&0) {
            0
        } else {
            body.windows(2)
                .position(|pair| pair == b"\n\0")
                .map_or(body.len(), |index| index + 1)
        };
        let (patch, next) = body.split_at(end);
        records = next;
        if !valid_oid(commit_oid) || !patch.ends_with(b"\n") || commits.len() > max_commits {
            return Err("invalid literal history record".into());
        }
        let (mut added, mut removed) = (0, 0);
        let mut in_hunk = false;
        for line in patch.split(|byte| *byte == b'\n') {
            if line.starts_with(b"diff --git ") {
                in_hunk = false;
            } else if line.starts_with(b"@@ ") {
                in_hunk = true;
            } else if in_hunk
                && let Some((&kind, body)) = line.split_first()
                && matches!(kind, b'+' | b'-')
                && matcher.is_match(body)
            {
                added += usize::from(kind == b'+');
                removed += usize::from(kind == b'-');
            }
        }
        let direction = match (added, removed) {
            (0, 0) => return Err("selected commit had no matching added or deleted lines".into()),
            (_, 0) => LiteralDirection::Introduced,
            (0, _) => LiteralDirection::Removed,
            _ => LiteralDirection::Mixed,
        };
        commits.push(LiteralHistoryCommit {
            commit_oid: commit_oid.to_string(),
            added_matching_lines: added,
            removed_matching_lines: removed,
            direction,
        });
    }
    let commits_truncated = commits.len() > max_commits;
    commits.truncate(max_commits);
    Ok(LiteralHistory {
        head_commit_oid: oid.to_string(),
        paths,
        literal,
        commits,
        commits_truncated,
    })
}
