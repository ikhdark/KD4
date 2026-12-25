//! Owns when two spellings name the same file.

use std::collections::BTreeMap;
use std::path::Path;

/// Case folding is allowed only in an ordinary directory whose child-name
/// policy is known to be case-insensitive. Unknown policy never merges proof.
pub(in crate::tools::source_path_repair) struct CaseKeys<'a> {
    root: &'a Path,
    cache: std::cell::RefCell<BTreeMap<String, bool>>,
}

impl<'a> CaseKeys<'a> {
    pub(in crate::tools::source_path_repair) fn new(root: &'a Path) -> Self {
        Self { root, cache: std::cell::RefCell::new(BTreeMap::new()) }
    }

    fn insensitive(&self, parent: &str) -> bool {
        if let Some(cached) = self.cache.borrow().get(parent).copied() {
            return cached;
        }
        let insensitive = (parent.is_empty() || valid_path(parent))
            && codex_file_system::PinnedDirectory::open(&self.root.join(parent))
                .and_then(|directory| directory.case_sensitive())
                .ok().flatten() == Some(false);
        self.cache.borrow_mut().insert(parent.to_owned(), insensitive);
        insensitive
    }

    pub(super) fn observe_ordinary(&self, directory: &str, pinned: &codex_file_system::PinnedDirectory) {
        self.cache
            .borrow_mut()
            .entry(directory.to_owned())
            .or_insert_with(|| pinned.case_sensitive().ok().flatten() == Some(false));
    }

    pub(in crate::tools::source_path_repair) fn path(&self, path: &str) -> String {
        let mut offset: usize = 0;
        let mut key = String::with_capacity(path.len());
        for part in path.split('/') {
            if offset > 0 {
                key.push('/');
            }
            // Do not guess Unicode expansions in a filesystem key.
            if self.insensitive(&path[..offset.saturating_sub(1)]) {
                key.push_str(&part.to_ascii_lowercase());
            } else {
                key.push_str(part);
            }
            offset += part.len() + 1;
        }
        key
    }

    pub(in crate::tools::source_path_repair) fn strip_prefix(&self, path: &str, prefix: &str) -> Option<usize> {
        let mut offset: usize = 0;
        let mut parts = path.split('/');
        for expected in prefix.split('/') {
            let found = parts.next()?;
            if found != expected && !(found.eq_ignore_ascii_case(expected)
                && self.insensitive(&path[..offset.saturating_sub(1)]))
            {
                return None;
            }
            offset += found.len() + 1;
        }
        Some(offset.min(path.len()))
    }

    pub(super) fn matches_literal(&self, literal: &str, path: &str) -> bool {
        let literal = literal.replace('\\', "/");
        if literal.contains('/') {
            self.strip_prefix(&literal, path) == Some(literal.len())
                && literal.split('/').count() == path.split('/').count()
        } else {
            let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
            literal == leaf || (literal.eq_ignore_ascii_case(leaf) && self.insensitive(parent))
        }
    }
}

pub(super) fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0', '\n', '\r', '*', '?', '"', '<', '>', '|'])
        && path.split('/').all(|part| {
            !part.is_empty() && !part.ends_with(['.', ' ']) && part != "." && part != ".."
        })
}

pub(in crate::tools::source_path_repair) fn diagnostic_path(path: &str) -> bool {
    valid_path(path)
}
