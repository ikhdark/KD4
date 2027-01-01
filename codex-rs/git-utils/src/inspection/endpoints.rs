//! Owns resolving the two sides of a comparison to exact objects.

use std::path::Path;

use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::revision::resolve_read_revision;
use crate::revision::valid_oid;
use crate::operations::GitCommandControl;
use super::DiffEndpoint;
use super::DiffEndpointKind;
use super::DiffComparison;
use super::MergeBaseSelection;

const INVALID_MERGE_BASE: &str = "invalid merge-base identity";

fn endpoint(
    root: &Path,
    revision: String,
    control: &GitCommandControl,
) -> Result<DiffEndpoint, String> {
    let commit_oid = resolve_read_revision(root, &revision, control)?;
    let tree_oid = read_git(
        root,
        &["rev-parse", "--verify", &format!("{commit_oid}^{{tree}}")],
        1024,
        control,
    )?
    .trim()
    .to_string();
    if !valid_oid(&tree_oid) {
        return Err("Git did not return one tree identity".into());
    }
    Ok(DiffEndpoint {
        kind: DiffEndpointKind::CommitTree,
        revision: Some(revision),
        commit_oid: Some(commit_oid),
        tree_oid: Some(tree_oid),
    })
}

fn sole_merge_base(
    root: &Path,
    base: &DiffEndpoint,
    head: &DiffEndpoint,
    control: &GitCommandControl,
) -> Result<DiffEndpoint, String> {
    if read_git(root, &["rev-parse", "--is-shallow-repository"], 1024, control)?.trim()
        != "false"
    {
        return Err("merge-base comparison requires non-shallow local history".into());
    }
    let base = base.commit_oid.as_deref().ok_or("missing base commit")?;
    let head = head.commit_oid.as_deref().ok_or("missing head commit")?;
    let output = read_git_command(
        root,
        &["merge-base", "--all", base, head],
        128 * 1024,
        control,
    )?;
    if !output.status.success() {
        if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
            return Err("merge-base comparison found no common ancestor".into());
        }
        return Err(format!(
            "merge-base ancestry unavailable: {}",
            crate::operations::read::git_diagnostic(&output.stderr)
        ));
    }
    let ids = String::from_utf8(output.stdout).map_err(|_| "invalid merge-base identities")?;
    let bases: Vec<&str> = ids.split_whitespace().collect();
    match bases.as_slice() {
        [oid] if valid_oid(oid) => endpoint(root, (*oid).to_string(), control),
        [_] => Err(INVALID_MERGE_BASE.into()),
        _ => Err(format!(
            "merge-base comparison requires exactly one common ancestor; found {}",
            bases.len()
        )),
    }
}

fn live_endpoint(kind: DiffEndpointKind) -> DiffEndpoint {
    DiffEndpoint {
        kind,
        revision: None,
        commit_oid: None,
        tree_oid: None,
    }
}

pub(super) fn resolve_endpoints(
    root: &Path,
    control: &GitCommandControl,
    comparison: DiffComparison,
    use_merge_base: bool,
    base: Option<String>,
    head: Option<String>,
) -> Result<(DiffEndpoint, DiffEndpoint, Option<MergeBaseSelection>), String> {
    let (from, to) = match comparison {
        DiffComparison::Revisions => (
            endpoint(
                root,
                base.ok_or("revisions comparison requires base")?,
                control,
            )?,
            endpoint(
                root,
                head.ok_or("revisions comparison requires head")?,
                control,
            )?,
        ),
        DiffComparison::All | DiffComparison::Staged | DiffComparison::Unstaged => {
            let live = live_endpoint(if comparison == DiffComparison::Staged {
                DiffEndpointKind::Index
            } else {
                DiffEndpointKind::WorkingTree
            });
            if base.is_some() || head.is_some() {
                return Err("base/head are only valid for revisions comparisons".into());
            }
            if comparison == DiffComparison::Unstaged {
                (live_endpoint(DiffEndpointKind::Index), live)
            } else {
                // Do not confuse a broken/missing HEAD object with an unborn branch.
                let head_ref = read_git_command(
                    root,
                    &["rev-parse", "--verify", "--quiet", "HEAD"],
                    1024,
                    control,
                )?;
                if head_ref.status.success() {
                    let oid = String::from_utf8(head_ref.stdout).map_err(|_| "invalid HEAD")?;
                    (
                        endpoint(root, oid.trim().to_string(), control)?,
                        live,
                    )
                } else {
                    let branch = read_git(
                        root,
                        &["symbolic-ref", "--quiet", "HEAD"],
                        32 * 1024,
                        control,
                    )?;
                    let exists = read_git_command(
                        root,
                        &["show-ref", "--verify", "--quiet", branch.trim()],
                        1024,
                        control,
                    )?;
                    if exists.status.code() != Some(1) {
                        return Err("HEAD is unavailable, not an unborn branch".into());
                    }
                    let tree = read_git(
                        root,
                        &["hash-object", "-t", "tree", "--stdin"],
                        1024,
                        control,
                    )?
                    .trim()
                    .to_string();
                    (
                        DiffEndpoint {
                            kind: DiffEndpointKind::EmptyTree,
                            revision: None,
                            commit_oid: None,
                            tree_oid: Some(tree),
                        },
                        live,
                    )
                }
            }
        }
    };
    let (from, merge_base_selection) = if use_merge_base {
        let actual_base = sole_merge_base(root, &from, &to, control)?;
        (actual_base, Some(MergeBaseSelection { requested_base: from }))
    } else {
        (from, None)
    };
    Ok((from, to, merge_base_selection))
}
