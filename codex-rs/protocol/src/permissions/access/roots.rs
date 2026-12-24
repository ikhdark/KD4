//! Project resolved access rules into writable roots and unreadable globs.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::permissions::FileSystemAccessMode;
use crate::permissions::FileSystemPath;
use crate::permissions::FileSystemSandboxKind;
use crate::permissions::FileSystemSandboxPolicy;
use crate::permissions::GitdirCache;
use crate::permissions::PROTECTED_METADATA_PATH_NAMES;
use crate::permissions::ResolvedFileSystemEntry;
use crate::permissions::dedup_absolute_paths;
use crate::permissions::legacy::WritableRoot;
use crate::permissions::normalize_effective_absolute_path;

use super::PathAccessIndex;
use super::RestrictionIndex;
use super::restriction_path_components;
use super::strip_denied_root_prefix;

impl FileSystemSandboxPolicy {
    /// Returns the writable roots together with read-only carveouts resolved
    /// against the provided cwd.
    pub fn get_writable_roots_with_cwd(&self, cwd: &Path) -> Vec<WritableRoot> {
        if self.has_full_disk_write_access() {
            return Vec::new();
        }

        let entries = self.resolved_entries_with_cwd(cwd);
        Self::writable_roots(
            cwd,
            &entries,
            &PathAccessIndex::new(&entries),
            &mut GitdirCache::default(),
        )
    }

    fn writable_roots(
        cwd: &Path,
        resolved_entries: &[ResolvedFileSystemEntry],
        index: &PathAccessIndex,
        gitdirs: &mut GitdirCache,
    ) -> Vec<WritableRoot> {
        let mut effective_writes = HashMap::new();
        let mut writable_entries = Vec::new();
        for entry in resolved_entries
            .iter()
            .filter(|entry| entry.access.can_write())
        {
            let can_write = *effective_writes
                .entry(&entry.path)
                .or_insert_with(|| index.can_write(entry.path.as_path(), || false));
            if can_write {
                writable_entries.push(&entry.path);
            }
        }
        if writable_entries.is_empty() {
            return Vec::new();
        }

        let carveouts: Vec<_> = resolved_entries
            .iter()
            .filter(|entry| !entry.access.can_write())
            .filter_map(|entry| {
                let can_write = *effective_writes
                    .entry(&entry.path)
                    .or_insert_with(|| index.can_write(entry.path.as_path(), || false));
                (!can_write).then_some(&entry.path)
            })
            .collect();
        let mut normalized_paths = HashMap::new();
        for &path in writable_entries.iter().chain(&carveouts) {
            normalized_paths
                .entry(path)
                .or_insert_with(|| normalize_effective_absolute_path(path.clone()));
        }

        // Group the raw aliases by effective path, retaining first-seen root order
        // and the order of aliases used to rebase logical carveouts.
        let mut roots: Vec<(&AbsolutePathBuf, Vec<&AbsolutePathBuf>)> = Vec::new();
        let mut root_indices = HashMap::new();
        let mut seen_writable_entries = HashSet::new();
        for path in writable_entries {
            if !seen_writable_entries.insert(path) {
                continue;
            }
            let root = &normalized_paths[path];
            let index = *root_indices.entry(root).or_insert_with(|| {
                roots.push((root, Vec::new()));
                roots.len() - 1
            });
            roots[index].1.push(path);
        }
        let normalized_cwd = AbsolutePathBuf::from_absolute_path(cwd).ok().map(|cwd| {
            normalized_paths
                .get(&cwd)
                .cloned()
                .unwrap_or_else(|| normalize_effective_absolute_path(cwd))
        });

        let carveouts_by_root = writable_root_carveouts(&roots, &carveouts, &normalized_paths);
        roots
            .into_iter()
            .zip(carveouts_by_root)
            .map(|((root, raw_writable_roots), carveouts)| {
                // Filesystem-root policies stay in their effective canonical form
                // so root-wide aliases do not create duplicate top-level masks.
                // Example: keep `/var/...` normalized under `/` instead of
                // materializing both `/var/...` and `/private/var/...`.
                // Nested symlink paths under a writable root stay logical so
                // downstream sandboxes can still bind the real target while
                // masking the user-visible symlink inode when needed.
                let preserve_raw_carveout_paths = root.as_path().parent().is_some();
                let protected_metadata_names =
                    protected_metadata_names_for_writable_root(index, root, &raw_writable_roots);
                let protect_missing_dot_codex = normalized_cwd.as_ref() == Some(root);
                let mut read_only_subpaths: Vec<AbsolutePathBuf> = gitdirs
                    .default_read_only_subpaths(root, protect_missing_dot_codex)
                    .into_iter()
                    .filter(|path| !index.access.contains_key(path.as_path()))
                    .collect();
                // Narrower explicit non-write entries carve out broader writable roots.
                // More specific write entries still remain writable because they appear
                // as separate WritableRoot values and are checked independently.
                // Preserve symlink path components that live under the writable root
                // so the Windows sandbox can still mask the symlink inode itself.
                // Example: if `<root>/.codex -> <root>/decoy`, the sandbox must still see
                // `<root>/.codex`, not only the resolved `<root>/decoy`.
                read_only_subpaths.extend(carveouts.into_iter().filter_map(|path| {
                    // Preserve the literal in-root path whenever the carveout
                    // itself lives under this writable root, even if following
                    // symlinks would resolve back to the root or escape outside
                    // it. Downstream needs the raw path to mask the symlink inode.
                    // Examples:
                    // - `<root>/linked-private -> <root>/decoy-private`
                    // - `<root>/linked-private -> /tmp/outside-private`
                    // - `<root>/alias-root -> <root>`
                    if preserve_raw_carveout_paths && path != root {
                        if path.as_path().starts_with(root.as_path()) {
                            return Some(path.clone());
                        }
                        if let Some(rebased) = raw_writable_roots.iter().find_map(|raw_root| {
                            let suffix = path.as_path().strip_prefix(raw_root.as_path()).ok()?;
                            (!suffix.as_os_str().is_empty()).then(|| root.join(suffix))
                        }) {
                            return Some(rebased);
                        }
                    }

                    // A differently cased restriction is not a new grant.
                    // Rebase it under the literal root for downstream masks.
                    let rebase_denied_path = |path: &AbsolutePathBuf, base: &AbsolutePathBuf| {
                        let suffix = strip_denied_root_prefix(path.as_path(), base.as_path())?;
                        (!suffix.as_os_str().is_empty()).then(|| root.join(suffix))
                    };
                    if preserve_raw_carveout_paths {
                        if let Some(rebased) = rebase_denied_path(path, root) {
                            return Some(rebased);
                        }
                        for raw_root in &raw_writable_roots {
                            if let Some(rebased) = rebase_denied_path(path, raw_root) {
                                return Some(rebased);
                            }
                        }
                    }

                    let effective_path = &normalized_paths[path];
                    if effective_path != root
                        && effective_path.as_path().starts_with(root.as_path())
                    {
                        Some(effective_path.clone())
                    } else {
                        rebase_denied_path(effective_path, root)
                    }
                }));
                WritableRoot {
                    protected_metadata_names,
                    root: root.clone(),
                    // Preserve literal in-root protected paths like `.git` and
                    // `.codex` so downstream sandboxes can still detect and mask
                    // the symlink itself instead of only its resolved target.
                    read_only_subpaths: dedup_absolute_paths(read_only_subpaths),
                }
            })
            .collect()
    }

    /// Returns unreadable glob patterns resolved against the provided cwd.
    pub fn get_unreadable_globs_with_cwd(&self, cwd: &Path) -> Vec<String> {
        if !matches!(self.kind, FileSystemSandboxKind::Restricted) {
            return Vec::new();
        }

        let mut patterns = self
            .entries
            .iter()
            .filter(|entry| entry.access == FileSystemAccessMode::Deny)
            .filter_map(|entry| match &entry.path {
                FileSystemPath::GlobPattern { pattern } => {
                    // Only the supplied pattern is glob syntax; cwd is a literal path.
                    let literal_cwd = globset::escape(&cwd.to_string_lossy());
                    Some(AbsolutePathBuf::resolve_path_against_base(
                        pattern,
                        literal_cwd,
                    ))
                }
                FileSystemPath::Path { .. } | FileSystemPath::Special { .. } => None,
            })
            .map(|pattern| pattern.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        patterns.sort();
        patterns.dedup();
        patterns
    }
}

/// Associate carveouts with only those writable roots that could contain them.
/// Index both the literal and effective names, then keep input carveout order
/// for the rebase and deduplication rules in the projection.
fn writable_root_carveouts<'a>(
    roots: &[(&AbsolutePathBuf, Vec<&AbsolutePathBuf>)],
    carveouts: &[&'a AbsolutePathBuf],
    normalized_paths: &HashMap<&AbsolutePathBuf, AbsolutePathBuf>,
) -> Vec<Vec<&'a AbsolutePathBuf>> {
    let mut literal_roots = RestrictionIndex::<Vec<usize>>::new();
    let mut effective_roots = RestrictionIndex::<Vec<usize>>::new();
    for (i, (root, aliases)) in roots.iter().enumerate() {
        let key = restriction_path_components(root.as_path());
        if root.as_path().parent().is_some() {
            literal_roots
                .entry(restriction_path_components(root.as_path()))
                .or_default()
                .push(i);
            for alias in aliases {
                literal_roots
                    .entry(restriction_path_components(alias.as_path()))
                    .or_default()
                    .push(i);
            }
        }
        effective_roots.entry(key).or_default().push(i);
    }

    let mut by_root = vec![Vec::new(); roots.len()];
    for (position, &path) in carveouts.iter().enumerate() {
        for (candidate, index) in [
            (path, &literal_roots),
            (&normalized_paths[path], &effective_roots),
        ] {
            let components = restriction_path_components(candidate.as_path());
            for depth in 1..components.len() {
                if let Some(root_indices) = index.get(&components[..depth]) {
                    for &i in root_indices {
                        if by_root[i].last().is_none_or(|&(last, _)| last != position) {
                            by_root[i].push((position, path));
                        }
                    }
                }
            }
        }
    }
    by_root
        .into_iter()
        .map(|paths| paths.into_iter().map(|(_, path)| path).collect())
        .collect()
}

fn protected_metadata_names_for_writable_root(
    index: &PathAccessIndex,
    root: &AbsolutePathBuf,
    raw_writable_roots: &[&AbsolutePathBuf],
) -> Vec<String> {
    let mut protected_names = Vec::new();
    for metadata_name in PROTECTED_METADATA_PATH_NAMES {
        let mut metadata_paths = vec![root.join(*metadata_name)];
        metadata_paths.extend(
            raw_writable_roots
                .iter()
                .map(|raw_root| raw_root.join(*metadata_name)),
        );

        if metadata_paths
            .iter()
            .all(|metadata_path| !index.can_write(metadata_path.as_path(), || false))
        {
            protected_names.push((*metadata_name).to_string());
        }
    }
    protected_names
}
