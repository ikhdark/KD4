//! Owns validating revision text and resolving it to exact commit objects.

use crate::operations::GitCommandControl;
use crate::operations::read::read_git;

pub(crate) fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn validate_read_revision(revision: &str) -> Result<(), String> {
    if revision.trim().is_empty() || revision.contains(['\0', '\n', '\r']) {
        return Err("revision must be a nonempty Git commit revision".into());
    }
    Ok(())
}

pub(crate) fn resolve_read_revision(
    root: &std::path::Path,
    revision: &str,
    control: &GitCommandControl,
) -> Result<String, String> {
    validate_read_revision(revision)?;
    let oid = read_git(root, &[
        "rev-parse", "--verify", "--end-of-options", &format!("{revision}^{{commit}}"),
    ], 1024, control)?.trim().to_string();
    if !valid_oid(&oid) {
        return Err("Git did not return one immutable commit identity".into());
    }
    Ok(oid)
}
