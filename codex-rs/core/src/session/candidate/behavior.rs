//! Which changed files still need a run. This comes from published changes, not from a checklist.

use super::Paths;
use super::RuntimeGap;
use super::Session;
use super::TurnContext;
use super::Uncovered;
use super::WorkerPaths;
use super::deletions::without_unused_deletions;
use super::project::Project;
use super::project::without_ignored;
use super::unfinished_work::Contents;
use crate::tools::handlers::workspace::Left;
use crate::tools::handlers::workspace::changed_later_by_others;
use crate::turn_diff_tracker::LastEdit;
use codex_utils_absolute_path::normalize_for_native_workdir;
use codex_verification::adapter::FileChanges;
use codex_verification::changes::can_run;
use codex_verification::runs::Edit;
use codex_verification::runs::Layout;
use codex_verification::runs::Miss;
use codex_verification::runs::Ran;
use codex_verification::runs::Recorded;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default)]
struct Evidence {
    local: Option<LastEdit>,
    workers: Vec<Option<Layout>>,
}

impl Evidence {
    /// `digest` is that of the content that this session answers for. If only others changed the file
    /// since, `left` is what it had left.
    fn observe(self, path: PathBuf, source: Option<&[u8]>, digest: Option<&str>, left: Option<&Left>) -> Option<Edit> {
        // Others can have made a file anew that this session had deleted.
        let source = source.filter(|_| left.is_none_or(|left| left.content.is_some()));
        let done = left.map(|left| left.done);
        let mut segments = self.workers;
        let edit = match self.local {
            Some(mut last) => {
                segments.push(last.take_layout());
                last.as_observed(path, source, done)?
            }
            None if source.is_some() => Edit::of_file(path, done.map(|at| Recorded { at, is_current: true })),
            None => return Some(Edit::of_deletion(path, done)),
        };
        // A run remains necessary for the last code change, even when a different
        // writer added the comment. A missing link falls back to the physical edit.
        if let Some(layout) = digest.and_then(|sha| Layout::ending_at(sha, segments)) {
            return edit.after_layout(layout.last_code_edit, layout.original_sha256);
        }
        Some(edit)
    }
}

/// A changed file as it lies on disk. Everything that is said about it refers to this one state.
struct Observed {
    path: PathBuf,
    evidence: Evidence,
    source: Option<Vec<u8>>,
    digest: Option<String>,
    /// It still is what this session left.
    is_own: bool,
}

/// What this session left of the files that other sessions changed after it. They answer for what they
/// did, and a run of this session's own edit still counts.
async fn left_to_others(files: &[Observed], session: &Session, turn: &TurnContext) -> BTreeMap<PathBuf, Left> {
    let others = files.iter().filter(|file| !file.is_own).map(|file| {
        let last = file.evidence.local.as_ref().and_then(LastEdit::own);
        (file.path.clone(), file.digest.clone(), last)
    });
    let others = others.collect::<Vec<_>>();
    let root = super::root_thread(session).await;
    changed_later_by_others(turn.config.codex_home.as_path(), &root, others).await
}

/// The edits that a run has to cover, and the contents that this session answers for.
async fn edits(files: Vec<Observed>, others: Arc<BTreeMap<PathBuf, Left>>) -> (Vec<Edit>, Contents) {
    let edits = tokio::task::spawn_blocking(move || {
        let mut edits = Vec::new();
        let mut contents = Contents::new();
        for Observed { path, evidence, source, digest, .. } in files {
            let left = others.get(&path);
            // Runs and layout edits of this session are known by the content that it left.
            let digest = left.map_or(digest, |left| left.content.clone());
            if let Some(edit) = evidence.observe(path, source.as_deref(), digest.as_deref(), left) {
                contents.insert(edit.path.clone(), digest.clone());
                edits.push(if left.is_some() { edit.left_as(digest) } else { edit });
            }
        }
        (edits, contents)
    });
    edits.await.unwrap_or_default()
}

#[derive(Default)]
pub(super) struct Required {
    /// With the last edit, where the session recorded it.
    files: BTreeMap<PathBuf, Evidence>,
    /// What some worker changed is not known.
    unknown: bool,
}

/// What the runs so far say about the changed files.
#[derive(Default)]
pub(super) struct Assessed {
    pub(super) gap: Option<RuntimeGap>,
    pub(super) failed_last: Option<(String, Miss)>,
    pub(super) ran: Vec<Ran>,
}

impl Required {
    pub(super) fn observe(tracker: &crate::turn_diff_tracker::TurnDiffTracker) -> Self {
        Self::of_edits(tracker.behavior_edits())
    }

    pub(super) fn of_edits(edits: BTreeMap<PathBuf, LastEdit>) -> Self {
        let edits = edits.into_iter();
        let files = edits.map(|(path, last)| (path, Evidence { local: Some(last), ..Default::default() }));
        Self { files: files.collect(), unknown: false }
    }

    pub(super) fn add_worker_file(&mut self, root: &Path, name: &str, layouts: &codex_agent_task_store::HostLayouts) {
        if !can_run(Path::new(name)) {
            return;
        }
        self.files.entry(root.join(name)).or_default().workers.push(layouts.get(name).cloned());
    }

    /// The files that have to run, and whether all of them are known and could be read.
    async fn read(self, project: &Arc<Project>) -> (Vec<Observed>, bool) {
        let Self { files, unknown } = self;
        let project = Arc::clone(project);
        let observed = tokio::task::spawn_blocking(move || {
            let mut complete = !unknown;
            let mut observed = Vec::new();
            for (path, evidence) in files {
                if !project.has_to_run(&path) {
                    continue;
                }
                // A failed read is not a deletion.
                let source = match std::fs::read(&path) {
                    Ok(source) => Some(source),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => {
                        complete = false;
                        continue;
                    }
                };
                if source.as_deref().is_some_and(|bytes| codex_tool_artifacts::source::code_sections::typescript_only_types(&path, bytes)) {
                    continue;
                }
                let digest = source.as_deref().map(crate::tool_history::sha256);
                let is_own = evidence.local.as_ref().is_some_and(|last| last.is_own_state(source.as_deref()));
                observed.push(Observed { path, evidence, source, digest, is_own });
            }
            (observed, complete)
        });
        observed.await.unwrap_or_default()
    }

    /// The files that a run can cover.
    pub(super) async fn into_files(self, project: &Arc<Project>) -> FileChanges {
        let (files, _) = self.read(project).await;
        let (edits, _) = edits(files, Arc::default()).await;
        let (removed, changed): (Vec<_>, Vec<_>) = edits.into_iter().partition(|edit| edit.deleted);
        let paths = |edits: Vec<Edit>| edits.into_iter().map(|edit| edit.path).collect();
        FileChanges { changed: paths(changed), removed: paths(removed) }
    }

    pub(super) async fn include_worker(&mut self, session: &Session, turn: &TurnContext, worker: &WorkerPaths) {
        self.unknown |= worker.unsealed;
        if worker.scopes.is_empty() {
            return;
        }
        let root = worker.root.clone();
        let repository_id = worker.repository_id.clone();
        let workspace_id = worker.workspace_id.clone();
        let scopes = worker.scopes.clone();
        // Recheck the original scope for a correction or failed writer.
        // A sealed first handoff supplies the complete observed scoped delta.
        let Ok(Some((root, now))) = tokio::task::spawn_blocking(move || {
            let now = super::SourceManifest::recapture_matching(&root, &repository_id, &workspace_id, &scopes)?;
            // The assignment stores a canonical root. Name its files the way the edit
            // tracker does, or a file that both changed would be listed twice.
            Some((normalize_for_native_workdir(&root), now))
        })
        .await
        else {
            self.unknown = true;
            return;
        };
        let names = match &worker.baseline {
            Some(before) => super::own_changes(session, turn, &root, before, &now, /*sealed_at*/ None).await,
            None => worker.scopes.iter().map(|scope| scope.path.clone()).collect(),
        };
        for name in names {
            self.add_worker_file(&root, &name, &worker.layouts);
        }
    }

    pub(super) fn include_workers(&mut self, workers: &mut Paths) {
        self.unknown |= workers.unavailable || workers.runtime.unknown;
        for (path, evidence) in std::mem::take(&mut workers.runtime.files) {
            self.files.entry(path).or_default().workers.extend(evidence.workers);
        }
    }

    /// `is_beside`: the turn has nothing to do with these files, so it is not asked for them.
    pub(super) async fn assess(self, session: &Session, turn: &TurnContext, is_beside: bool) -> Assessed {
        let project = super::project(turn);
        let work = super::work(turn);
        let (files, is_complete) = self.read(&project).await;
        let others = Arc::new(left_to_others(&files, session, turn).await);
        let (edits, mut contents) = edits(files, Arc::clone(&others)).await;
        let mut assessed = Assessed::default();
        if !edits.is_empty() {
            // A saved success survives a restart, but must not hide a more recent failure.
            let origins = edits.iter().filter_map(|edit| {
                Some((edit.path.clone(), edit.before_layout.clone()?))
            }).collect();
            let ran = work.ran(&contents, &origins);
            let mut judgement = crate::tools::runs::judge(session, edits).await;
            assessed.failed_last = judgement.failed_last;
            assessed.ran = judgement.ran;
            judgement.not_run.retain(|open| {
                contents.remove(&open.edit.path);
                if !ran.contains(&open.edit.path) {
                    return true;
                }
                if let Some((text, miss @ (Miss::Failed(_) | Miss::Crashed | Miss::Refused))) = &open.nearest {
                    assessed.failed_last.get_or_insert_with(|| (text.clone(), *miss));
                }
                false
            });
            // What ran after others had changed a file was not only what this session left.
            contents.retain(|path, _| others.get(path).is_none_or(|left| {
                assessed.ran.iter().all(|ran| ran.path != *path || ran.started < left.until)
            }));
            work.record_runs(contents, origins);
            let open = without_unused_deletions(without_ignored(&project, judgement.not_run).await).await;
            if !open.is_empty() {
                let paths = open.iter().map(|file| file.edit.path.clone());
                let may_ask = !is_beside && !work.asked_for(paths).await;
                assessed.gap = Some(RuntimeGap::Uncovered(Uncovered::new(&project, open, may_ask)));
            }
        }
        if assessed.gap.is_none() && !is_complete {
            assessed.gap = Some(RuntimeGap::UnknownEndpoints);
        }
        assessed
    }
}
