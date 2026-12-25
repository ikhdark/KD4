use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use super::DiffComparison;
use super::DiffInspection;
use super::DiffRequest;
use super::MAX_INSPECTION_ENTRIES;
use super::capture_diff;
use super::repository_root;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::operations::read::read_git_lossy;
use crate::operations::read::spawn_git_read;
use crate::revision::valid_oid;

const RANGE_SELECTION: &str = "base..head: reachable from head, excluding commits reachable from base; no path filtering";
const ALL_PARENTS: &str = "follow all parents; include each merge once";
const FIRST_PARENT_ONLY: &str = "follow only first parents at merges; include merge commits once";
const RANGE_STATISTICS_SCOPE: &str = "endpoint trees only; never a sum of per-commit statistics; paths restrict only endpoint_diff";

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeTraversal {
    AllParents,
    FirstParent,
}

impl RangeTraversal {
    pub const ALL: [Self; 2] = [Self::AllParents, Self::FirstParent];
}

#[derive(Serialize)]
pub struct RangeCommit {
    pub commit_oid: String,
    pub parent_oids: Vec<String>,
    pub is_merge: bool,
    pub subject: String,
}

#[derive(Serialize)]
pub struct CommitRangeSummary {
    pub endpoint_diff: DiffInspection,
    pub traversal: RangeTraversal,
    pub selection: &'static str,
    pub merge_handling: &'static str,
    pub merge_bases: Vec<String>,
    pub base_is_ancestor: Option<bool>,
    pub head_is_ancestor: Option<bool>,
    pub history_complete: bool,
    pub total_commits: usize,
    pub commits: Vec<RangeCommit>,
    pub commits_truncated: bool,
    pub statistics_scope: &'static str,
}

pub async fn summarize_commit_range(
    cwd: PathBuf,
    request: DiffRequest,
    traversal: RangeTraversal,
    max_commits: usize,
) -> Result<CommitRangeSummary, String> {
    if request.comparison != DiffComparison::Revisions
        || request.use_merge_base
        || !(1..=MAX_INSPECTION_ENTRIES).contains(&max_commits)
    {
        return Err("range summary requires two revisions and 1..1000 commits".into());
    }
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let endpoint_diff = capture_diff(&root, request, control)?;
        let base = endpoint_diff.from.commit_oid.as_deref().ok_or("missing base")?;
        let head = endpoint_diff.to.commit_oid.as_deref().ok_or("missing head")?;
        let history_complete = read_git(&root, &["rev-parse", "--is-shallow-repository"], 1024, control)?.trim() == "false";
        let merge = read_git_command(&root, &["merge-base", "--all", base, head], 128 * 1024, control)?;
        if !merge.status.success() && merge.status.code() != Some(1) {
            return Err(format!("Git ancestry unavailable: {}", crate::historical::git_diagnostic(&merge.stderr)));
        }
        let merge_bases = String::from_utf8(merge.stdout).map_err(|_| "invalid merge bases")?
            .split_whitespace().map(str::to_string).collect::<Vec<_>>();
        if merge_bases.iter().any(|oid| !valid_oid(oid)) { return Err(super::endpoints::INVALID_MERGE_BASE.into()); }
        let ancestry = |oid: &str| if merge_bases.iter().any(|base| base == oid) { Some(true) } else if history_complete { Some(false) } else { None };
        let base_is_ancestor = ancestry(base);
        let head_is_ancestor = ancestry(head);
        let excluded = format!("^{base}");
        let mut walk = vec![head, &excluded];
        if matches!(traversal, RangeTraversal::FirstParent) { walk.push("--first-parent"); }
        let mut count_args = vec!["rev-list", "--count"];
        count_args.extend(walk.iter().copied());
        count_args.push("--");
        let total_commits = read_git(&root, &count_args, 1024, control)?.trim().parse::<usize>().map_err(|_| "invalid commit count")?;
        let limit = format!("--max-count={max_commits}");
        let mut log_args = vec!["log", "-z", "--format=%H%x00%P%x00%s", "--topo-order", "--no-decorate", "--no-patch", "--no-show-signature", "--encoding=UTF-8", &limit];
        log_args.extend(walk);
        log_args.push("--");
        // Subjects without an encoding header may hold legacy bytes; decode
        // them lossily rather than fail the summary. IDs stay ASCII.
        let log = read_git_lossy(&root, &log_args, 2 * 1024 * 1024, control)?;
        let fields = log.split_terminator('\0').collect::<Vec<_>>();
        if fields.len() % 3 != 0 { return Err("invalid Git commit records".into()); }
        let (records, _) = fields.as_chunks::<3>();
        let raw_parents = crate::historical::read_raw_commit_parents(
            &root,
            records.iter().filter(|record| !history_complete && record[1].is_empty())
                .map(|record| record[0]),
            1024 * 1024,
            control,
        )?;
        let mut commits = Vec::new();
        for &[commit_oid, parents, subject] in records {
            let mut parent_oids = parents.split_whitespace().map(str::to_string).collect::<Vec<_>>();
            if !history_complete && parent_oids.is_empty() {
                // The pretty log hides parents at a shallow boundary.
                parent_oids = raw_parents.get(commit_oid).ok_or(crate::revision::RAW_BOUNDARY_COMMIT_MISSING)?.clone();
            }
            if !valid_oid(commit_oid) || parent_oids.iter().any(|oid| !valid_oid(oid)) { return Err("invalid commit identity".into()); }
            commits.push(RangeCommit { commit_oid: commit_oid.into(), is_merge: parent_oids.len() > 1, parent_oids, subject: subject.into() });
        }
        if commits.len() != total_commits.min(max_commits) { return Err("Git commit count/list mismatch".into()); }
        Ok(CommitRangeSummary { endpoint_diff, traversal,
            selection: RANGE_SELECTION,
            merge_handling: match traversal { RangeTraversal::AllParents => ALL_PARENTS, RangeTraversal::FirstParent => FIRST_PARENT_ONLY },
            merge_bases, base_is_ancestor, head_is_ancestor, history_complete,
            total_commits, commits_truncated: total_commits > commits.len(), commits,
            statistics_scope: RANGE_STATISTICS_SCOPE,
        })
    })
    .await
}
