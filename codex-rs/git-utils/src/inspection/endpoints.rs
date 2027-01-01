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
const CHECKED_OUT: &str = "HEAD";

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

/// The commit that is checked out, or the empty tree before the first commit.
fn checked_out(root: &Path, control: &GitCommandControl) -> Result<DiffEndpoint, String> {
    // Do not confuse a broken/missing HEAD object with an unborn branch.
    let head = read_git_command(root, &["rev-parse", "--verify", "--quiet", CHECKED_OUT], 1024, control)?;
    if head.status.success() {
        let oid = String::from_utf8(head.stdout).map_err(|_| "invalid HEAD")?;
        return endpoint(root, oid.trim().to_string(), control);
    }
    let branch = read_git(root, &["symbolic-ref", "--quiet", CHECKED_OUT], 32 * 1024, control)?;
    let exists = read_git_command(root, &["show-ref", "--verify", "--quiet", branch.trim()], 1024, control)?;
    if exists.status.code() != Some(1) {
        return Err("HEAD is unavailable, not an unborn branch".into());
    }
    let tree = read_git(root, &["hash-object", "-t", "tree", "--stdin"], 1024, control)?;
    Ok(DiffEndpoint {
        kind: DiffEndpointKind::EmptyTree,
        revision: None,
        commit_oid: None,
        tree_oid: Some(tree.trim().to_string()),
    })
}

/// The revision names a branch, whose own changes start where it left the other side.
fn names_branch(root: &Path, revision: &str, control: &GitCommandControl) -> Result<bool, String> {
    if revision.starts_with('-') || matches!(revision, CHECKED_OUT | "@") {
        return Ok(false);
    }
    let output =
        read_git_command(root, &["rev-parse", "--verify", "--quiet", "--symbolic-full-name", revision], 32 * 1024, control)?;
    let name = String::from_utf8_lossy(&output.stdout);
    let branch = name.trim();
    let short = ["refs/heads/", "refs/remotes/"].into_iter().find_map(|kind| branch.strip_prefix(kind));
    // `main@{1}` is a commit that the branch had before.
    Ok(output.status.success()
        && short.is_some_and(|short| {
            revision == short || revision == branch || short.strip_suffix("/HEAD") == Some(revision)
                || revision.ends_with("@{u}") || revision.ends_with("@{upstream}")
        }))
}

pub(super) struct Endpoints {
    pub(super) comparison: DiffComparison,
    pub(super) from: DiffEndpoint,
    pub(super) to: DiffEndpoint,
    pub(super) merge_base: Option<MergeBaseSelection>,
}

/// Without a comparison, a `head` means two revisions and no `head` the working tree.
pub(super) fn resolve_endpoints(
    root: &Path,
    control: &GitCommandControl,
    comparison: Option<DiffComparison>,
    mut use_merge_base: Option<bool>,
    mut base: Option<String>,
    mut head: Option<String>,
) -> Result<Endpoints, String> {
    // Git's own forms: `main...topic` starts at the merge base, `main..topic` at `main`.
    if let (Some(range), None) = (&base, &head)
        && let Some((left, right)) = range.split_once("..")
    {
        let from_merge_base = right.starts_with('.');
        let right = right.strip_prefix('.').unwrap_or(right);
        let side = |name: &str| Some(if name.is_empty() { CHECKED_OUT.to_owned() } else { name.to_owned() });
        use_merge_base = use_merge_base.or(Some(from_merge_base));
        (base, head) = (side(left), side(right));
    }
    let comparison =
        comparison.unwrap_or(if head.is_some() { DiffComparison::Revisions } else { DiffComparison::All });
    let branch = match &base {
        Some(base) if use_merge_base.is_none() => names_branch(root, base, control)?,
        _ => false,
    };
    let revision = |revision: String| endpoint(root, revision, control);
    // What the base is compared with is a commit, or the working tree on top of one.
    let (from, tip, to) = match comparison {
        DiffComparison::Revisions => (
            revision(base.ok_or("revisions comparison requires base")?)?,
            Some(revision(head.unwrap_or_else(|| CHECKED_OUT.to_owned()))?),
            None,
        ),
        DiffComparison::All if head.is_some() => return Err("a comparison with the working tree takes no head".into()),
        DiffComparison::All => match base {
            Some(base) => {
                (revision(base)?, Some(checked_out(root, control)?), Some(live_endpoint(DiffEndpointKind::WorkingTree)))
            }
            None => (checked_out(root, control)?, None, Some(live_endpoint(DiffEndpointKind::WorkingTree))),
        },
        DiffComparison::Staged | DiffComparison::Unstaged if base.is_some() || head.is_some() => {
            return Err("staged and unstaged comparisons take neither base nor head".into());
        }
        DiffComparison::Staged => (checked_out(root, control)?, None, Some(live_endpoint(DiffEndpointKind::Index))),
        DiffComparison::Unstaged => {
            (live_endpoint(DiffEndpointKind::Index), None, Some(live_endpoint(DiffEndpointKind::WorkingTree)))
        }
    };
    let start = match &tip {
        Some(tip) if use_merge_base == Some(true) => Some(sole_merge_base(root, &from, tip, control)?),
        // The commits themselves are compared if there is no single merge base, or if the branch
        // already holds all of the other side, where the merge base would hide every difference.
        Some(tip) if branch => {
            sole_merge_base(root, &from, tip, control).ok().filter(|start| start.commit_oid != tip.commit_oid)
        }
        None if use_merge_base == Some(true) => return Err("merge-base comparison requires base".into()),
        _ => None,
    };
    let to = to.or(tip).ok_or("missing head identity")?;
    let (from, merge_base) = match start {
        Some(start) => (start, Some(MergeBaseSelection { requested_base: from })),
        None => (from, None),
    };
    Ok(Endpoints { comparison, from, to, merge_base })
}
