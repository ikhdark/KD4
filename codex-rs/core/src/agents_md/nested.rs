//! Owns the lookup of AGENTS.md files below the directories that the session's instructions cover.
//!
//! Reads and edits only note the directory they touched. The instruction
//! refresh before the next model request looks a noted directory up once, with
//! the rules of the root lookup, and rereads what it found like the root files.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use codex_conversation::context::world_state::NestedAgentsMdDocument;
use codex_conversation::context::world_state::NestedAgentsMdState;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;

use crate::config::Config;
use super::InstructionProvenance;
use super::LoadedAgentsMd;
use super::ProjectDocOmission;
use super::ProjectDocOmissionRecovery;
use super::ProjectInstructionsDiscovery;
use super::RetainedProjectDoc;
use super::aggregate_project_doc_omission_notice;
use super::discovery::EnvironmentProjectInstructionsDiscovery;
use super::discovery::MAX_CONCURRENT_DIRECTORY_SEARCHES;
use super::discovery::ProjectDocCandidate;
use super::discovery::find_candidate;
use super::discovery::find_candidates;
use super::discovery::owned_candidate_filenames;
use super::load_project_instructions_with_fallback;
use super::project_instruction_source_header;

const LOOKUP_FAILED: &str = "This directory's AGENTS.md instructions could not be read. Read its AGENTS.override.md or AGENTS.md before you edit files here.";

/// Where nested lookups apply, taken from the root lookup of the same request.
pub(crate) struct NestedScope {
    pub(super) environment_id: String,
    pub(super) cwd: PathUri,
    pub(super) native_cwd: AbsolutePathBuf,
    /// The topmost directory of the root lookup. Nothing outside it is looked up.
    pub(super) root: AbsolutePathBuf,
    pub(super) filesystem: Arc<dyn ExecutorFileSystem>,
}

impl NestedScope {
    fn covers(&self, directory: &AbsolutePathBuf) -> bool {
        self.native_cwd.as_path().starts_with(directory.as_path())
    }

    /// The directories between the covered ones and `directory`, topmost first.
    /// Empty outside the project root.
    async fn uncovered_chain(&self, directory: &AbsolutePathBuf) -> Vec<AbsolutePathBuf> {
        let directory = if directory.as_path().starts_with(self.root.as_path()) {
            directory.clone()
        } else {
            // Another spelling of a project directory: an alias or a short name.
            let resolve = |path: &AbsolutePathBuf| {
                let path = PathUri::from_abs_path(path);
                async move { self.filesystem.canonicalize(&path).await?.to_abs_path() }
            };
            let (Ok(target), Ok(root)) = (resolve(directory).await, resolve(&self.root).await)
            else {
                return Vec::new();
            };
            let Ok(relative) = target.as_path().strip_prefix(root.as_path()) else {
                return Vec::new();
            };
            self.root.join(relative)
        };
        let mut chain = directory
            .ancestors()
            .take_while(|ancestor| !self.covers(ancestor))
            .collect::<Vec<_>>();
        chain.reverse();
        chain
    }
}

/// Directories whose instructions were found by one lookup. They share the
/// size limit of the root lookup, so one batch never changes another's text.
struct Batch {
    directories: Vec<AbsolutePathBuf>,
    loaded: LoadedAgentsMd,
    sources: Vec<RetainedProjectDoc>,
    documents: Vec<NestedAgentsMdDocument>,
}

impl Batch {
    fn retained_bytes(&self) -> usize {
        self.sources.iter().map(|source| source.read.retained_data.len()).sum()
    }
}

#[derive(Default)]
struct State {
    /// Directories already looked up, with or without a file.
    known: HashSet<AbsolutePathBuf>,
    /// Directories noted since the last lookup.
    noted: BTreeMap<AbsolutePathBuf, Noted>,
    /// Oldest first. Reread before every model request.
    batches: Vec<Arc<Batch>>,
    /// Files beyond the size limit of what a new context repeats.
    let_go: Vec<LetGo>,
    current: Arc<NestedAgentsMdState>,
}

#[derive(Clone, Default)]
struct Noted {
    edited: BTreeSet<AbsolutePathBuf>,
    /// The context may hold instructions of this directory. If the file is
    /// gone, the model must be told so.
    given: bool,
}

#[derive(Clone)]
struct LetGo {
    directory: PathUri,
    omission: ProjectDocOmission,
}

impl State {
    fn lookup_again(&mut self) {
        self.known.clear();
        self.let_go.clear();
        for batch in self.batches.drain(..) {
            for directory in &batch.directories {
                self.noted.entry(directory.clone()).or_default().given = true;
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct NestedGuidance {
    state: StdMutex<State>,
    omission_recovery: Option<ProjectDocOmissionRecovery>,
}

impl NestedGuidance {
    pub(crate) fn with_thread_id(thread_id: String) -> Self {
        Self {
            state: StdMutex::default(),
            omission_recovery: Some(ProjectDocOmissionRecovery::new(thread_id)),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn current(&self) -> Arc<NestedAgentsMdState> {
        Arc::clone(&self.state().current)
    }

    pub(crate) fn note_read(&self, file: &AbsolutePathBuf) {
        let Some(directory) = file.parent() else {
            return;
        };
        let mut state = self.state();
        if !state.known.contains(&directory) {
            state.noted.entry(directory).or_default();
        }
    }

    pub(crate) fn note_edit(&self, config: &Config, file: &AbsolutePathBuf) {
        let Some(directory) = file.parent() else {
            return;
        };
        let is_guidance = file.as_path().file_name().and_then(|name| name.to_str()).is_some_and(
            |name| {
                super::project_doc_candidate_filenames(config)
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(name))
            },
        );
        let mut state = self.state();
        if is_guidance {
            // The session itself changed what the lookup finds here.
            state.known.remove(&directory);
            state.noted.entry(directory).or_default();
        } else if !state.known.contains(&directory) {
            state.noted.entry(directory).or_default().edited.insert(file.clone());
        }
    }

    /// History was replaced. A directory without instructions may be looked up
    /// again; the instructions still tracked are given again with the new context.
    pub(crate) fn context_replaced(&self) {
        self.state().known.clear();
    }

    /// Take over the directories whose instructions a saved context contains.
    pub(crate) fn restore(&self, directories: impl IntoIterator<Item = AbsolutePathBuf>) {
        let mut state = self.state();
        state.known.clear();
        for directory in directories {
            state.noted.entry(directory).or_default().given = true;
        }
    }

    /// Runs under the refresh gate of the root instructions.
    pub(crate) async fn refresh(&self, config: &Config, scope: &NestedScope, same_scope: bool) {
        let (noted, mut known, batches, mut let_go) = {
            let mut state = self.state();
            if !same_scope {
                state.lookup_again();
            }
            if state.noted.is_empty() && state.batches.is_empty() {
                state.current = Arc::default();
                return;
            }
            (state.noted.clone(), state.known.clone(), state.batches.clone(), state.let_go.clone())
        };
        let names = owned_candidate_filenames(config);
        let filesystem = scope.filesystem.as_ref();
        let mut next = Vec::with_capacity(batches.len() + 1);
        for batch in &batches {
            known.extend(batch.directories.iter().cloned());
            let found = find_candidates(filesystem, &names, &batch.directories).await;
            next.push(Arc::new(
                self.load(config, scope, batch.directories.clone(), found, &HashSet::new(), Some(batch)).await,
            ));
        }
        let mut settled = HashSet::new();
        let mut unknown = Vec::new();
        let mut edits = Vec::new();
        let mut given = HashSet::new();
        for (directory, note) in &noted {
            let chain = scope.uncovered_chain(directory).await;
            if let Some(nearest) = chain.last() {
                if !note.edited.is_empty() {
                    edits.push((nearest.clone(), &note.edited));
                }
                if note.given {
                    given.insert(nearest.clone());
                }
            }
            for directory in chain {
                if !known.contains(&directory) && settled.insert(directory.clone()) {
                    unknown.push(directory);
                }
            }
            settled.insert(directory.clone());
        }
        let mut edited = Vec::new();
        if let Some(batch) = self.look_up(config, scope, &names, unknown, &given, &next).await {
            for (directory, files) in edits {
                if batch.directories.iter().any(|found| {
                    directory.as_path().starts_with(found.as_path())
                }) {
                    edited.extend(files.iter().map(|file| file.display().to_string()));
                }
            }
            let_go.retain(|file: &LetGo| {
                !batch.sources.iter().any(|source| {
                    source.candidate.path.parent().as_ref() == Some(&file.directory)
                })
            });
            next.push(Arc::new(batch));
        }
        // Bound what a new context repeats. A directory let go stays known, and
        // its text stays in this context. A new context names the file instead
        // and gives it again at the next read or edit.
        let mut retained = next.iter().map(|batch| batch.retained_bytes()).sum::<usize>();
        let exceeding = next
            .iter()
            .take(next.len().saturating_sub(1))
            .take_while(|batch| {
                let exceeds = retained > config.project_doc_max_bytes;
                retained -= if exceeds { batch.retained_bytes() } else { 0 };
                exceeds
            })
            .count();
        for batch in next.drain(..exceeding) {
            settled.extend(batch.directories.iter().cloned());
            let_go.extend(batch.sources.iter().filter_map(|source| {
                let path = &source.candidate.path;
                Some(LetGo {
                    directory: path.parent()?,
                    omission: ProjectDocOmission::new(
                        &scope.environment_id, &scope.cwd, path, source.read.original_bytes,
                    ),
                })
            }));
        }
        let omitted = let_go.iter().map(|file| file.omission.clone()).collect::<Vec<_>>();
        let omission_notice = match &self.omission_recovery {
            _ if omitted.is_empty() => None,
            Some(recovery) => Some(recovery.notice(config, &omitted).await),
            None => Some(aggregate_project_doc_omission_notice(&omitted)),
        };
        let current = NestedAgentsMdState {
            documents: next.iter().flat_map(|batch| batch.documents.iter().cloned()).collect(),
            tracked: next
                .iter()
                .flat_map(|batch| batch.directories.iter().map(native_directory))
                .collect(),
            edited,
            omission_notice,
        };
        let mut state = self.state();
        state.noted.retain(|directory, _| !noted.contains_key(directory));
        state.known.extend(settled);
        state.batches = next;
        state.let_go = let_go;
        state.current = Arc::new(current);
    }

    async fn look_up(
        &self,
        config: &Config,
        scope: &NestedScope,
        names: &[String],
        directories: Vec<AbsolutePathBuf>,
        given: &HashSet<AbsolutePathBuf>,
        batches: &[Arc<Batch>],
    ) -> Option<Batch> {
        let filesystem = scope.filesystem.as_ref();
        let searches = futures::stream::iter(directories)
            .map(|directory| async move {
                let found = find_candidate(filesystem, names, &directory).await;
                (directory, found)
            })
            .buffered(MAX_CONCURRENT_DIRECTORY_SEARCHES)
            .collect::<Vec<_>>()
            .await;
        // Two spellings of one directory must not give the same file twice.
        let mut files: Option<HashSet<PathUri>> = None;
        let mut found_in = Vec::new();
        let mut candidates = Vec::new();
        let mut failed = HashSet::new();
        for (directory, found) in searches {
            match found {
                Ok(None) if given.contains(&directory) => found_in.push(directory),
                Ok(None) => {}
                Ok(Some(candidate)) => {
                    if files.is_none() {
                        let mut known = HashSet::new();
                        for source in batches.iter().flat_map(|batch| &batch.sources) {
                            known.insert(file_identity(filesystem, &source.candidate.path).await);
                        }
                        files = Some(known);
                    }
                    let identity = file_identity(filesystem, &candidate.path).await;
                    if files.as_mut().is_some_and(|files| files.insert(identity)) {
                        found_in.push(directory);
                        candidates.push(candidate);
                    }
                }
                Err(error) => {
                    tracing::error!(target: super::LOG_TARGET, directory = %directory.display(),
                        "error trying to find nested AGENTS.md docs: {error:#}");
                    failed.insert(directory.clone());
                    found_in.push(directory);
                }
            }
        }
        if found_in.is_empty() {
            return None;
        }
        Some(self.load(config, scope, found_in, Ok(candidates), &failed, None).await)
    }

    async fn load(
        &self,
        config: &Config,
        scope: &NestedScope,
        directories: Vec<AbsolutePathBuf>,
        found: io::Result<Vec<ProjectDocCandidate>>,
        failed: &HashSet<AbsolutePathBuf>,
        previous: Option<&Arc<Batch>>,
    ) -> Batch {
        let with_file = found.as_ref().ok().map(|candidates| {
            candidates.iter().filter_map(|candidate| candidate.path.parent()).collect::<Vec<_>>()
        });
        let load = Box::pin(load_project_instructions_with_fallback(
            config,
            None,
            ProjectInstructionsDiscovery {
                workspace: Some(EnvironmentProjectInstructionsDiscovery {
                    environment_id: scope.environment_id.clone(),
                    cwd: scope.cwd.clone(),
                    filesystem: Arc::clone(&scope.filesystem),
                    result: found,
                }),
                nested_scope: None,
                complete: true,
            },
            self.omission_recovery.as_ref(),
            previous.map(|batch| (&batch.loaded, batch.sources.as_slice())),
        ))
        .await;
        let loaded = load.loaded.unwrap_or_default();
        let mut texts = BTreeMap::new();
        let mut omission_notice = None;
        for entry in &loaded.entries {
            match &entry.provenance {
                InstructionProvenance::Project { source_path, .. } => {
                    if let Some(directory) = source_path.parent() {
                        let header = project_instruction_source_header(source_path);
                        texts.insert(directory.to_string(), format!("{header}{}", entry.contents));
                    }
                }
                InstructionProvenance::Internal => omission_notice = Some(entry.contents.clone()),
            }
        }
        let documents = directories
            .iter()
            .filter_map(|directory| {
                let uri = PathUri::from_abs_path(directory);
                let text = texts.remove(&uri.to_string()).or_else(|| {
                    match &with_file {
                        // Found, but empty or beyond the size limit.
                        Some(with_file) if with_file.contains(&uri) && load.complete => {
                            // One notice names every omitted file of the batch.
                            omission_notice.take()
                        }
                        Some(with_file) if with_file.contains(&uri) => Some(LOOKUP_FAILED.into()),
                        // The file is gone.
                        Some(_) if !failed.contains(directory) => None,
                        Some(_) | None => Some(LOOKUP_FAILED.into()),
                    }
                })?;
                Some(NestedAgentsMdDocument { directory: native_directory(directory), text })
            })
            .collect();
        Batch { directories, loaded, sources: load.retained_sources, documents }
    }
}

async fn file_identity(filesystem: &dyn ExecutorFileSystem, path: &PathUri) -> PathUri {
    filesystem.canonicalize(path).await.unwrap_or_else(|_| path.clone())
}

fn native_directory(directory: &AbsolutePathBuf) -> String {
    directory.display().to_string()
}