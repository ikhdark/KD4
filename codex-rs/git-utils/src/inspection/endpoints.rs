//! Owns resolving the two sides of a comparison to exact objects.

use std::path::Path;

use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::revision::resolve_read_revision;
use crate::revision::valid_oid;
use crate::operations::GitCommandControl;
use super::DiffEndpoint;
use super::DiffEndpointKind;

pub(super) fn endpoint(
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

pub(super) fn sole_merge_base(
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
            crate::historical::git_diagnostic(&output.stderr)
        ));
    }
    let ids = String::from_utf8(output.stdout).map_err(|_| "invalid merge-base identities")?;
    let bases: Vec<&str> = ids.split_whitespace().collect();
    match bases.as_slice() {
        [oid] if valid_oid(oid) => endpoint(root, (*oid).to_string(), control),
        [_] => Err("invalid merge-base identity".into()),
        _ => Err(format!(
            "merge-base comparison requires exactly one common ancestor; found {}",
            bases.len()
        )),
    }
}

pub(super) fn live_endpoint(kind: DiffEndpointKind) -> DiffEndpoint {
    DiffEndpoint {
        kind,
        revision: None,
        commit_oid: None,
        tree_oid: None,
    }
}
