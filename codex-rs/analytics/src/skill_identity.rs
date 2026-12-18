//! Derive local skill identities from repository context and normalized paths.

use sha1::Digest;
use std::path::Path;

pub(crate) fn skill_id_for_local_skill(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &Path,
    skill_name: &str,
) -> String {
    let path = normalize_path_for_skill_id(repo_url, repo_root, skill_path);
    let mut hasher = sha1::Sha1::new();
    hasher.update(b"skill-identity-v2\0");
    if let Some(url) = repo_url {
        hasher.update(b"repo\0");
        hash_skill_identity_component(&mut hasher, url);
    } else {
        hasher.update(b"personal\0");
    }
    hash_skill_identity_component(&mut hasher, &path);
    hash_skill_identity_component(&mut hasher, skill_name);
    hex::encode(sha1::Digest::finalize(hasher))
}

fn hash_skill_identity_component(hasher: &mut sha1::Sha1, component: &str) {
    hasher.update((component.len() as u64).to_be_bytes());
    hasher.update(component.as_bytes());
}

/// Returns a normalized path for skill ID construction.
///
/// - Repo-scoped skills use a path relative to the repo root.
/// - User/admin/system skills use an absolute path.
pub(crate) fn normalize_path_for_skill_id(
    repo_url: Option<&str>,
    repo_root: Option<&Path>,
    skill_path: &Path,
) -> String {
    let resolved_path =
        std::fs::canonicalize(skill_path).unwrap_or_else(|_| skill_path.to_path_buf());
    match (repo_url, repo_root) {
        (Some(_), Some(root)) => {
            let resolved_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            resolved_path
                .strip_prefix(&resolved_root)
                .unwrap_or(resolved_path.as_path())
                .to_string_lossy()
                .replace('\\', "/")
        }
        _ => resolved_path.to_string_lossy().replace('\\', "/"),
    }
}
