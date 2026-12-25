//! Owns how two agent paths in one tree relate.

use codex_protocol::AgentPath;

/// Whether `reference` can only mean an ancestor of `author`: a parent or
/// root alias (`root` and `..` are reserved agent names), or an absolute path
/// above it.
pub(crate) fn is_ancestor_reference(author: &AgentPath, reference: &str) -> bool {
    let reference = reference.trim();
    let path = reference.trim_end_matches('/');
    matches!(reference, "parent" | "root" | ".." | "/")
        || (!path.is_empty() && is_strict_descendant(author.as_str(), path))
}

pub(crate) fn agent_parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

pub(super) fn descendant_suffix<'a>(path: &'a str, ancestor: &str) -> Option<&'a str> {
    path.strip_prefix(ancestor)?.strip_prefix('/')
}

pub(crate) fn is_strict_descendant(path: &str, ancestor: &str) -> bool {
    descendant_suffix(path, ancestor).is_some()
}

pub(crate) fn is_self_or_descendant(path: &str, ancestor: &str) -> bool {
    path == ancestor || is_strict_descendant(path, ancestor)
}

pub(super) fn paths_overlap(left: &AgentPath, right: &AgentPath) -> bool {
    agent_matches_prefix(Some(left), right) || agent_matches_prefix(Some(right), left)
}

// Root listing includes even pathless live entries. It is not a grant of
// descendant authority for waits, nudges or messages.
pub(crate) fn agent_matches_prefix(agent_path: Option<&str>, prefix: &AgentPath) -> bool {
    prefix.is_root() || agent_path.is_some_and(|path| is_self_or_descendant(path, prefix.as_str()))
}
