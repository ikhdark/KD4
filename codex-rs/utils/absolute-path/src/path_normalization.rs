use std::path::Path;
use std::path::PathBuf;

pub fn normalize_for_path_comparison(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    path.as_ref().canonicalize()
}

/// Compare paths after applying Codex's filesystem normalization.
///
/// If either path cannot be canonicalized, compare native components after
/// simplifying safe Windows verbatim prefixes. Do not fold case in this
/// fallback: a Windows directory can distinguish names by case.
pub fn paths_match_after_normalization(left: impl AsRef<Path>, right: impl AsRef<Path>) -> bool {
    let left = left.as_ref();
    let right = right.as_ref();
    if left == right {
        return true;
    }
    if let Ok(canonical_left) = normalize_for_path_comparison(left)
        && let Ok(canonical_right) = normalize_for_path_comparison(right)
    {
        return canonical_left == canonical_right;
    }
    crate::normalize_path_for_platform(left) == crate::normalize_path_for_platform(right)
}

pub fn normalize_for_native_workdir(path: impl AsRef<Path>) -> PathBuf {
    crate::normalize_path_for_platform(path.as_ref()).into_owned()
}

