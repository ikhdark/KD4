//! Owns what the model is told when a path could not be read.

/// Conventional project-doc names get a nonthrowing discovery receipt on
/// absence. The name chooses the response format, not prerequisite optionality.
pub(super) fn uses_project_doc_discovery_receipt(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = name.split('.').next().unwrap_or(name);
    stem.eq_ignore_ascii_case("README") || stem.eq_ignore_ascii_case("AGENTS")
}
