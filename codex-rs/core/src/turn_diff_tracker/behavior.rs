//! Net runnable edits of a turn and of the work that it goes on with, not command intent or delivery scope.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_verification::adapter::FileChanges;
use codex_verification::changes::can_run;
use codex_verification::runs::Edit;
use codex_verification::runs::Layout;
use codex_verification::runs::Recorded;
use serde::Deserialize;
use serde::Serialize;

use super::PlanEndpoints;
use super::TrackedContent;
use super::TrackedPath;
use super::TurnDiffTracker;
use super::render::git_blob_oid;
use crate::tool_history::sha256;
use crate::tools::handlers::workspace::OwnEdit;

/// Keep only endpoint identities across turns, never file bodies or an execution verdict.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct BehaviorEdits {
    changes: BTreeMap<PathBuf, Change>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Change {
    before: Before,
    /// The identity of its content, if the file exists.
    current: Option<String>,
    /// The hash by which the shared record of edits names the same content, where this session left it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    /// When this session changed or deleted it. Unknown where someone else did.
    at: Option<SystemTime>,
    moved_to: Option<PathBuf>,
    // Older layout records didn't bind the final bytes or preserve callable source.
    #[serde(default, rename = "bound_layout", skip_serializing_if = "Option::is_none")]
    layout: Option<Layout>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Before {
    Absent,
    Content(String),
    /// Something else changed the file as well, so any state of it counts as a change.
    Unknown,
}

impl From<Option<String>> for Before {
    fn from(content: Option<String>) -> Self {
        content.map_or(Self::Absent, Self::Content)
    }
}

impl Change {
    fn follow(&mut self, mut next: Change) {
        if let Some(layout) = next.layout.as_mut() && layout.last_code_edit.is_none() {
            if self.current.is_none() || Before::from(self.current.clone()) != next.before {
                next.layout = None;
            } else if self.is_net() {
                if let Some(previous) = self.layout.take() {
                    if previous.current_sha256 != layout.original_sha256 {
                        next.layout = None;
                    } else {
                        layout.original_sha256 = previous.original_sha256;
                        layout.last_code_edit = previous.last_code_edit;
                    }
                } else if let Some(at) = self.at {
                    layout.last_code_edit = Some(at);
                } else {
                    next.layout = None;
                }
            }
        }
        next.before = self.before.clone();
        *self = next;
    }

    fn is_net(&self) -> bool {
        match (&self.before, &self.current) {
            (Before::Unknown, _) => true,
            (Before::Absent, current) => current.is_some(),
            (Before::Content(before), current) => current.as_ref() != Some(before),
        }
    }
}

/// The last edit of a file.
pub(crate) struct LastEdit {
    before: Before,
    /// Absent for a deletion.
    content: Option<String>,
    sha256: Option<String>,
    layout: Option<Layout>,
    /// Absent where somebody else made it.
    at: Option<SystemTime>,
}

impl LastEdit {
    pub(crate) fn take_layout(&mut self) -> Option<Layout> {
        self.layout.take()
    }

    /// Whether this session made the edit, and the file still is what it left.
    pub(crate) fn is_own_state(&self, source: Option<&[u8]>) -> bool {
        self.at.is_some() && source.map(identity) == self.content
    }

    /// The edit as the shared record of edits names it. Nothing if this session did not make it.
    pub(crate) fn own(&self) -> Option<OwnEdit> {
        let is_known = self.content.is_none() || self.sha256.is_some();
        self.at.filter(|_| is_known).map(|at| OwnEdit { content: self.sha256.clone(), at })
    }

    /// The edit as the file lies on disk now, which can have changed since. Nothing if it is undone.
    /// `done` is a time at which this session was done with a file that only others changed since.
    pub(crate) fn as_observed(self, path: PathBuf, source: Option<&[u8]>, done: Option<SystemTime>) -> Option<Edit> {
        let now = source.map(identity);
        if Before::from(now.clone()) == self.before {
            return None;
        }
        let is_current = done.is_some() || now == self.content;
        let at = done.or(self.at);
        Some(match now {
            Some(_) => Edit::of_file(path, at.map(|at| Recorded { at, is_current })),
            None => Edit::of_deletion(path, at.filter(|_| is_current)),
        })
    }
}

/// A file that a command changed.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct CommandEdit {
    pub(crate) path: PathBuf,
    /// The identity of its content, if it existed.
    pub(crate) before: Option<String>,
    pub(crate) after: Option<String>,
    /// The hash of that content in the shared record of edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_sha256: Option<String>,
    pub(crate) at: SystemTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_layout: Option<Layout>,
}

/// The source identity of an edited file moved without a further content change.
pub(crate) struct MovedFile {
    source: PathBuf,
    destination: PathBuf,
    at: SystemTime,
    content: String,
}

impl MovedFile {
    /// Bind a run under the old name to exactly the observed destination bytes.
    pub(crate) fn observed(self) -> Option<(Edit, PathBuf, String)> {
        let source = std::fs::read(&self.destination).ok()?;
        if identity(&source) != self.content {
            return None;
        }
        let prior = Edit::of_file(self.source, Some(Recorded { at: self.at, is_current: true }));
        Some((prior, self.destination, sha256(&source)))
    }
}

/// Keep bounded syntax evidence beside, never in place of, the original content identity.
pub(crate) struct EditSource {
    content: Option<String>,
    syntax: Option<([u8; 32], String)>,
}

fn syntax(path: &Path, bytes: &[u8]) -> Option<[u8; 32]> {
    if bytes.len() > codex_verification::changes::MAX_SOURCE_BYTES {
        return None;
    }
    codex_tool_artifacts::source::code_sections::executable_syntax(path.to_str()?, std::str::from_utf8(bytes).ok()?)
}

impl EditSource {
    fn capture(path: &Path, bytes: Option<&[u8]>) -> Self {
        let syntax = bytes.and_then(|bytes| Some((syntax(path, bytes)?, sha256(bytes))));
        Self { content: bytes.map(identity), syntax }
    }

    pub(crate) fn read(path: &Path) -> Self {
        Self::capture(path, std::fs::read(path).ok().as_deref())
    }

    pub(crate) fn finish(self, path: PathBuf, bytes: Option<&[u8]>, at: SystemTime) -> CommandEdit {
        let after = bytes.map(identity);
        let after_sha256 = bytes.map(sha256);
        let changed = bytes.zip(after_sha256.clone()).filter(|_| self.content != after);
        let bound_layout = changed.and_then(|(bytes, current_sha256)| {
            let current = syntax(&path, bytes)?;
            let (original_sha256, last_code_edit) = match self.syntax {
                Some((key, sha)) if key == current => (sha, None),
                // A future writer can start a layout suffix at this exact version.
                _ => (current_sha256.clone(), Some(at)),
            };
            Some(Layout { original_sha256, current_sha256, last_code_edit })
        });
        CommandEdit { path, before: self.content, after, after_sha256, at, bound_layout }
    }
}

fn content_on_disk(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|content| identity(&content))
}

/// Git can change the ends of the lines when it writes a file. That is no edit.
fn identity(content: &[u8]) -> String {
    let is_kept = |(at, byte): &(usize, &u8)| **byte != b'\r' || content.get(at + 1) != Some(&b'\n');
    git_blob_oid(&content.iter().enumerate().filter(is_kept).map(|(_, byte)| *byte).collect::<Vec<_>>())
}

impl BehaviorEdits {
    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Identify every file by its content on disk instead of the last recorded edit.
    pub(super) fn read_current(&mut self) {
        for (path, change) in &mut self.changes {
            let current = content_on_disk(path);
            if change.current != current {
                (change.current, change.sha256, change.at, change.layout) = (current, None, None, None);
            }
        }
    }

    pub(super) fn inherit_early(&mut self, early: &Self) {
        for (path, next) in &early.changes {
            self.changes.entry(path.clone()).and_modify(|edit| edit.follow(next.clone())).or_insert_with(|| next.clone());
        }
    }

    /// `found` is the content that a patch found in the file. A command only tells what the file held when
    /// it started, and the edit can be another one that was made while it ran.
    fn record(&mut self, edit: CommandEdit, found: Option<Before>) -> &mut Change {
        let next = Change {
            before: edit.before.into(),
            current: edit.after,
            sha256: edit.after_sha256,
            at: Some(edit.at),
            moved_to: None,
            layout: edit.bound_layout,
        };
        match self.changes.entry(edit.path) {
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(next),
            std::collections::btree_map::Entry::Occupied(entry) => {
                let prior = entry.into_mut();
                // The same content again, after somebody else had changed it. What ran between had that.
                let is_restored = found.is_some_and(|found| found != Before::from(prior.current.clone()));
                if prior.current != next.current || is_restored {
                    prior.follow(next);
                }
                prior
            }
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
        self.destination(change).is_some_and(|(_, next)| next.is_net())
    }

    /// New names of files whose content did not change. Whatever refers to them
    /// by name changed in its own file.
    fn renamed(&self) -> BTreeSet<&Path> {
        self.changes
            .values()
            .filter(|change| change.current.is_none())
            .filter_map(|change| {
                let Before::Content(before) = &change.before else { return None };
                let (path, next) = self.destination(change)?;
                (next.before == Before::Absent && next.current.as_ref() == Some(before)).then_some(path)
            })
            .collect()
    }
}

impl PlanEndpoints {
    /// Restore committed effects, not the patch proposal or an inferred command intent.
    pub(crate) fn replay_patch(&self, effects: &codex_protocol::items::FileChangeEffects, at: SystemTime) -> bool {
        let mut edits = Vec::new();
        let mut complete = effects.exact;
        for effect in &effects.changes {
            let Ok(path) = effect.path.to_abs_path() else {
                complete = false;
                continue;
            };
            self.record(&path);
            if can_run(path.as_path()) {
                let before = EditSource::capture(path.as_path(), effect.before.as_deref().map(str::as_bytes));
                let mut edit = before.finish(path.to_path_buf(), effect.after.as_deref().map(str::as_bytes), at);
                if !effects.exact {
                    edit.bound_layout = None;
                }
                edits.push(edit);
            }
        }
        let _ = self.record_command_edits(&edits);
        complete
    }

    /// A command that changes a file by its name edits it like a patch.
    pub(crate) fn record_command_edits(&self, edits: &[CommandEdit]) -> Vec<MovedFile> {
        let mut moved = Vec::new();
        let mut endpoints = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let added = edits.iter().filter(|edit| edit.before.is_none());
        let added = added.filter_map(|edit| Some((edit.after.as_ref()?, &edit.path))).collect::<BTreeMap<_, _>>();
        for edit in edits {
            let moved_to = edit.before.as_ref().filter(|_| edit.after.is_none()).and_then(|content| added.get(content));
            if let Some(to) = moved_to
                && edit.path.extension() == to.extension()
                && let Some(previous) = endpoints.behavior.changes.get(&edit.path)
                && previous.current == edit.before && previous.is_net()
                && let (Some(at), Some(content)) = (previous.at, &previous.current)
            {
                moved.push(MovedFile {
                    source: edit.path.clone(), destination: (*to).clone(), at, content: content.clone(),
                });
            }
            endpoints.behavior.record(edit.clone(), /*found*/ None).moved_to = moved_to.map(|path| (*path).clone());
        }
        moved
    }
}

impl TurnDiffTracker {
    pub(super) fn record_behavior<'a>(
        &self, paths: impl Iterator<Item = &'a TrackedPath>, preimages: &HashMap<TrackedPath, Option<&str>>,
    ) {
        let mut endpoints = self
            .plan_endpoints
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = SystemTime::now();
        for key in paths {
            // Its native name is the same path. Only a patch outside this machine has none.
            let native = self.native_patch_paths.get(key).and_then(Option::as_ref);
            let path = native.map_or(key.path.as_path(), AbsolutePathBuf::as_path);
            if !can_run(path) {
                continue;
            }
            let oid = |text: &TrackedContent| identity(text.content.as_bytes());
            // Its recorded text can be older than what lies on disk.
            let is_exact = !self.unavailable_paths.contains(key);
            let preimage = preimages.get(key).map(|before| before.map(str::as_bytes));
            let recorded = if is_exact && let Some(before) = preimage {
                let after = self.current_by_path.get(key).map(|file| file.content.as_bytes());
                EditSource::capture(path, before).finish(path.to_owned(), after, now)
            } else {
                let tracked = self.current_by_path.get(key).map(|file| file.content.clone().into_bytes());
                let after = if is_exact { tracked } else { std::fs::read(path).ok() };
                let before = self.baseline_by_path.get(key).map(oid);
                CommandEdit {
                    path: path.to_owned(), before, after: after.as_deref().map(identity),
                    after_sha256: after.as_deref().map(sha256), at: now, bound_layout: None,
                }
            };
            let edit = endpoints.behavior.record(recorded, preimage.map(|before| before.map(identity).into()));
            if !is_exact {
                edit.layout = None;
                if !self.baseline_by_path.contains_key(key) {
                    edit.before = Before::Unknown;
                }
            }
            edit.moved_to = self
                .destination_by_origin
                .get(key)
                .and_then(|destination| self.native_patch_paths.get(destination)?.as_ref())
                .map(AbsolutePathBuf::to_path_buf);
        }
    }

    pub(crate) fn record_command_edits(&self, edits: &[CommandEdit]) -> Vec<MovedFile> {
        self.plan_endpoints.record_command_edits(edits)
    }

    pub(crate) fn behavior_edits(&self) -> BTreeMap<PathBuf, LastEdit> {
        self.plan_endpoints.behavior_edits()
    }
}

impl PlanEndpoints {
    fn behavior_changes<T>(
        &self,
        select: impl Fn(&BehaviorEdits, &Path, &Change) -> Option<T>,
    ) -> Vec<T> {
        let endpoints = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let edits = &endpoints.behavior;
        let renamed = edits.renamed();
        edits
            .changes
            .iter()
            .filter(|(path, change)| change.is_net() && !renamed.contains(path.as_path()))
            .filter_map(|(path, change)| select(edits, path, change))
            .collect()
    }

    /// Only surviving net edits need a run of the new source. The former consumers of a deleted
    /// file have to run, never an obsolete path.
    pub(crate) fn behavior_edits(&self) -> BTreeMap<PathBuf, LastEdit> {
        let surviving = |edits: &BehaviorEdits, path: &Path, change: &Change| {
            let Change { before, current, sha256, at, .. } = change.clone();
            let is_moved = current.is_none() && edits.surviving_move(change);
            (!is_moved).then(|| (path.to_owned(), LastEdit { before, content: current, sha256, at, layout: change.layout.clone() }))
        };
        self.behavior_changes(surviving).into_iter().collect()
    }
}

impl TurnDiffTracker {
    /// Whether this turn itself edited one of these files. The endpoints also hold what
    /// earlier turns of unfinished work changed.
    pub(crate) fn edited_any(&self, files: &FileChanges) -> bool {
        self.baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .filter_map(|key| self.native_patch_paths.get(key)?.as_ref())
            .any(|path| files.changed.contains(path.as_path()) || files.removed.contains(path.as_path()))
    }
}
