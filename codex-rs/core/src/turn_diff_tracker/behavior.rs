//! Net runnable edits of a turn and its unfinished plan, not command intent or delivery scope.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_verification::adapter::FileChanges;
use codex_verification::changes::eligible_code;
use serde::Deserialize;
use serde::Serialize;

use super::TrackedContent;
use super::TrackedPath;
use super::TurnDiffTracker;
use super::render::git_blob_oid;

/// Keep only endpoint identities across turns, never file bodies or an execution verdict.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct BehaviorEdits {
    changes: BTreeMap<PathBuf, Change>,
    incomplete: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Change {
    original: Option<String>,
    current: Option<String>,
    moved_to: Option<PathBuf>,
}

impl BehaviorEdits {
    /// Identify every file by its content on disk instead of the last recorded edit.
    pub(super) fn read_current(&mut self) {
        for (path, change) in &mut self.changes {
            match std::fs::read(path) {
                Ok(content) => change.current = Some(git_blob_oid(&content)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => change.current = None,
                Err(_) => self.incomplete = true,
            }
        }
    }

    pub(super) fn inherit_early(&mut self, early: &Self) {
        self.incomplete |= early.incomplete;
        for (path, next) in &early.changes {
            self.changes
                .entry(path.clone())
                .and_modify(|edit| {
                    edit.current.clone_from(&next.current);
                    edit.moved_to.clone_from(&next.moved_to);
                })
                .or_insert_with(|| next.clone());
        }
    }

    /// The file that a moved file ended up as. The tracker collapses move chains
    /// within a turn. A continuation may move that destination again, or move a
    /// file back to its original name.
    fn destination<'a>(&'a self, mut change: &'a Change) -> Option<(&'a Path, &'a Change)> {
        for _ in 0..self.changes.len() {
            let path = change.moved_to.as_ref()?;
            let next = self.changes.get(path)?;
            if next.current.is_some() {
                return Some((path, next));
            }
            change = next;
        }
        None
    }

    fn surviving_move(&self, change: &Change) -> bool {
        self.destination(change)
            .is_some_and(|(_, next)| next.original != next.current)
    }

    /// New names of files whose content did not change. Whatever refers to them
    /// by name changed in its own file.
    fn renamed(&self) -> BTreeSet<&Path> {
        self.changes
            .values()
            .filter(|change| change.original.is_some() && change.current.is_none())
            .filter_map(|change| {
                let (path, next) = self.destination(change)?;
                (next.original.is_none() && next.current == change.original).then_some(path)
            })
            .collect()
    }
}

/// For edits outside the selected workspace, omit the drive or UNC root
/// without discarding any hidden directory in the actual endpoint.
fn volume_relative(path: &Path) -> &Path {
    let mut parts = path.components();
    if path.has_root() {
        let _ = parts.find(|part| *part == std::path::Component::RootDir);
    }
    parts.as_path()
}

impl TurnDiffTracker {
    pub(super) fn record_behavior<'a>(&self, paths: impl Iterator<Item = &'a TrackedPath>) {
        let mut endpoints = self
            .plan_endpoints
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let edits = &mut endpoints.behavior;
        for key in paths {
            let native = self.native_patch_paths.get(key).and_then(Option::as_ref);
            let path = native.map_or(key.path.as_path(), AbsolutePathBuf::as_path);
            // A workspace may itself live beneath a hidden directory. Only
            // hidden paths inside it (including .local/scratch) are excluded.
            let relative = self.relative_workspace_path(key);
            let relative = relative
                .as_deref()
                .map(Path::new)
                .unwrap_or_else(|| volume_relative(path));
            if !eligible_code(relative) {
                continue;
            }
            if self.unavailable_paths.contains(key)
                || key.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID
                || native.is_none()
            {
                edits.incomplete = true;
                continue;
            }
            let oid = |text: &TrackedContent| text.blob_oid().to_owned();
            let edit = edits
                .changes
                .entry(path.to_owned())
                .or_insert_with(|| Change {
                    original: self.baseline_by_path.get(key).map(oid),
                    current: None,
                    moved_to: None,
                });
            edit.current = self.current_by_path.get(key).map(oid);
            edit.moved_to = self
                .destination_by_origin
                .get(key)
                .and_then(|destination| self.native_patch_paths.get(destination)?.as_ref())
                .map(AbsolutePathBuf::to_path_buf);
        }
    }

    fn behavior_paths(
        &self,
        select: impl Fn(&BehaviorEdits, &Change) -> bool,
    ) -> Option<BTreeSet<PathBuf>> {
        let endpoints = self
            .plan_endpoints
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let edits = &endpoints.behavior;
        if edits.incomplete {
            return None;
        }
        let renamed = edits.renamed();
        let mut result = BTreeSet::new();
        for (path, change) in &edits.changes {
            if change.original != change.current {
                if !self.valid {
                    return None;
                }
                if select(edits, change) && !renamed.contains(path.as_path()) {
                    result.insert(path.clone());
                }
            }
        }
        Some(result)
    }

    /// Only surviving net edits need a run of the new source.
    pub(crate) fn behavior_endpoints(&self) -> Option<BTreeSet<PathBuf>> {
        self.behavior_paths(|_, change| change.current.is_some())
    }

    /// Whether this turn itself edited one of these files. The endpoints also hold what
    /// earlier turns of an unfinished plan changed.
    pub(crate) fn edited_any(&self, files: &FileChanges) -> bool {
        self.baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .filter_map(|key| self.native_patch_paths.get(key)?.as_ref())
            .any(|path| files.changed.contains(path.as_path()) || files.removed.contains(path.as_path()))
    }

    /// Check the affected consumer of a removal, never execute an obsolete path.
    pub(crate) fn behavior_deletions(&self) -> Option<BTreeSet<PathBuf>> {
        self.behavior_paths(|edits, change| {
            change.current.is_none() && !edits.surviving_move(change)
        })
    }
}
