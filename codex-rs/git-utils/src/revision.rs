//! Owns validating revision text and resolving it to exact commit objects.

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command_with_input;

pub(crate) const RAW_BOUNDARY_COMMIT_MISSING: &str = "missing raw boundary commit";
const INVALID_RAW_PARENT: &str = "invalid raw commit parent";

pub(crate) fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Observation digests are always full SHA-256, independent of Git's object format.
pub(crate) fn valid_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Read raw parents without following grafted/shallow traversal metadata.
pub(crate) fn read_raw_commit_parents<'a>(
    root: &std::path::Path,
    oids: impl IntoIterator<Item = &'a str>,
    max_object_bytes: usize,
    control: &GitCommandControl,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let oids: std::collections::BTreeSet<_> = oids.into_iter().collect();
    let mut parents = std::collections::BTreeMap::new();
    if oids.is_empty() {
        return Ok(parents);
    }
    if !oids.iter().all(|oid| valid_oid(oid)) {
        return Err("invalid raw commit identity".into());
    }
    let mut input = Vec::new();
    for oid in &oids {
        input.extend_from_slice(oid.as_bytes());
        input.push(b'\n');
    }
    // Bound the whole batch as well as individual commit objects.
    let output = read_git_command_with_input(
        root, &["cat-file", "--batch"], None, &[], 16 * 1024 * 1024, control, Some(&input),
    )?;
    if !output.status.success() {
        return Err(format!("cannot read raw Git parents: {}", git_diagnostic(&output.stderr)));
    }
    let mut records = output.stdout.as_slice();
    for oid in oids {
        control.check().map_err(|error| error.to_string())?;
        let mut pieces = records.splitn(2, |byte| *byte == b'\n');
        let line = pieces.next().ok_or("missing raw commit batch header")?;
        let body = pieces.next().ok_or("incomplete raw commit batch header")?;
        let mut header = std::str::from_utf8(line)
            .map_err(|_| "invalid raw commit batch header")?
            .split(' ');
        if header.next() != Some(oid) || header.next() != Some("commit") {
            return Err(format!("raw Git commit {oid} unavailable or not a commit"));
        }
        let size = header.next().and_then(|size| size.parse::<usize>().ok())
            .filter(|size| *size <= max_object_bytes)
            .ok_or("raw Git commit exceeds its object limit")?;
        if header.next().is_some() || body.get(size) != Some(&b'\n') {
            return Err("invalid raw commit batch framing".into());
        }
        let object = &body[..size];
        records = &body[size + 1..];
        let end = object.windows(2).position(|pair| pair == b"\n\n")
            .ok_or("invalid raw commit header")?;
        let mut object_parents = Vec::new();
        for parent in object[..end].split(|byte| *byte == b'\n').filter_map(|line| line.strip_prefix(b"parent ")) {
            let parent = std::str::from_utf8(parent).map_err(|_| INVALID_RAW_PARENT)?;
            if !valid_oid(parent) {
                return Err(INVALID_RAW_PARENT.into());
            }
            object_parents.push(parent.to_owned());
        }
        parents.insert(oid.to_owned(), object_parents);
    }
    if !records.is_empty() {
        return Err("unexpected raw commit batch records".into());
    }
    Ok(parents)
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
