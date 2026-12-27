//! Owns the lookup of AGENTS.md files below the directories that the session's instructions cover.
//!
//! Reads and deferred patches note directories for the next model request.
//! The request refresh applies root lookup rules to those paths, and rereads
//! instruction sources it found in preceding requests.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use codex_conversation::context::world_state::NestedAgentsMdDocument;
use codex_conversation::context::world_state::NestedAgentsMdState;
use codex_conversation::instruction_snapshot::instruction_recovery;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;

use crate::config::Config;
use crate::session::turn_context::TurnEnvironment;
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

const LOOKUP_FAILED: &str = concat!(
    "Project instructions for this directory could not be established. ",
    "Before affected work, recover this directory's applicable AGENTS.override.md, AGENTS.md, or configured fallback in that order.",
);
const RETAINED_GUIDANCE: &str =
    "Previously read instructions follow; current contents could not be verified.";

/// Scope identity for an instruction refresh and the native accesses it covers.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct NestedOwner {
    environment_id: String,
    owner_id: String,
    native_cwd: AbsolutePathBuf,
    environment_identity: usize,
}

impl NestedOwner {
    pub(super) fn capture(environment: &TurnEnvironment) -> Self {
        Self {
            environment_id: environment.environment_id.clone(),
            owner_id: environment.owner_id(),
            native_cwd: environment.native_cwd().clone(),
            environment_identity: Arc::as_ptr(&environment.environment).cast::<()>() as usize,
        }
    }
}

/// Where nested lookups apply, taken from root discovery in the same environment.
pub(crate) struct NestedScope {
    pub(super) owner: NestedOwner,
    pub(super) cwd: PathUri,
    /// The topmost directory of the root lookup. Nothing outside it is looked up.
    pub(super) root: AbsolutePathBuf,
    pub(super) filesystem: Arc<dyn ExecutorFileSystem>,
}

impl NestedScope {
    fn same_scope(&self, other: &Self) -> bool {
        self.owner == other.owner && self.root == other.root
    }

    fn covers(&self, directory: &AbsolutePathBuf) -> bool {
        self.owner.native_cwd.as_path().starts_with(directory.as_path())
    }

    /// The directories between the covered ones and `directory`, topmost first.
    /// Empty outside the project root.
    pub(super) async fn uncovered_chain(&self, directory: &AbsolutePathBuf) -> Vec<AbsolutePathBuf> {
        if self.covers(directory) {
            return Vec::new();
        }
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

#[derive(Clone, Default)]
pub(crate) struct NestedObservation {
    pub(crate) model: Arc<NestedAgentsMdState>,
    pub(super) scope: Option<Arc<NestedScope>>,
    pub(super) known: Arc<HashSet<AbsolutePathBuf>>,
}

impl NestedObservation {
    pub(crate) fn applies_to(&self, scope: &NestedScope) -> bool {
        self.scope.as_ref().is_some_and(|previous| previous.same_scope(scope))
    }

    pub(crate) fn shares_coverage(&self, other: &Self) -> bool {
        match (&self.scope, &other.scope) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                Arc::ptr_eq(left, right) && Arc::ptr_eq(&self.known, &other.known)
            }
            _ => false,
        }
    }

    pub(crate) fn without_coverage(&self) -> Self {
        Self {
            model: Arc::clone(&self.model),
            ..Self::default()
        }
    }

    pub(crate) fn unobserved(scope: Arc<NestedScope>, previous: Option<&Self>) -> Self {
        let retained = previous.filter(|previous| previous.applies_to(&scope));
        let mut observation = retained.map_or_else(Self::default, Self::without_coverage);
        observation.scope = Some(scope);
        if !observation.model.refresh_timed_out {
            Arc::make_mut(&mut observation.model).refresh_timed_out = true;
        }
        observation
    }

    pub(crate) fn needs_section(&self, previous: Option<&serde_json::Value>) -> bool {
        !self.model.is_empty()
            || (self.scope.is_some() && previous.is_some_and(NestedAgentsMdState::pending_timeout))
    }
}

/// Directories whose instructions were found by one lookup. They share the
/// size limit of the root lookup, so one batch never changes another's text.
struct Batch {
    directories: Vec<AbsolutePathBuf>,
    loaded: LoadedAgentsMd,
    sources: Vec<RetainedProjectDoc>,
    documents: Vec<NestedAgentsMdDocument>,
    unverified: HashSet<AbsolutePathBuf>,
}

impl Batch {
    fn retained_bytes(&self) -> usize {
        self.sources.iter().map(|source| source.read.retained_data.len()).sum()
    }
}

#[derive(Default)]
struct State {
    /// Directories already looked up, with or without a file.
    known: Arc<HashSet<AbsolutePathBuf>>,
    /// Directories noted since the last lookup.
    noted: BTreeMap<AbsolutePathBuf, Noted>,
    /// Reads delivered before this session's workspace generation had a nested scope.
    pending_reads: HashMap<u64, BTreeSet<AbsolutePathBuf>>,
    pending_patches: HashMap<NestedOwner, BTreeSet<AbsolutePathBuf>>,
    /// Oldest first. Reread before every model request.
    batches: Vec<Arc<Batch>>,
    /// Files beyond the size limit of what a new context repeats.
    let_go: Vec<LetGo>,
    scope: Option<Arc<NestedScope>>,
}

#[derive(Clone, Default)]
struct Noted {
    edited: BTreeSet<AbsolutePathBuf>,
    patch: bool,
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
        self.known = Arc::default();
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

    pub(super) fn known_for_patch(&self, scope: &NestedScope) -> Arc<HashSet<AbsolutePathBuf>> {
        let state = self.state();
        if state.scope.as_ref().is_some_and(|current| current.same_scope(scope)) {
            Arc::clone(&state.known)
        } else {
            Arc::default()
        }
    }

    pub(super) fn note_patch_directories(
        &self,
        owner: NestedOwner,
        directories: BTreeSet<AbsolutePathBuf>,
    ) {
        self.state().pending_patches.entry(owner).or_default().extend(directories);
    }

    pub(crate) fn note_read(
        &self,
        generation: u64,
        environment: Option<&TurnEnvironment>,
        file: &AbsolutePathBuf,
    ) {
        let Some(directory) = file.parent() else {
            return;
        };
        let mut state = self.state();
        if let (Some(scope), Some(environment)) = (&state.scope, environment)
            && scope.owner == NestedOwner::capture(environment)
        {
            if !state.known.contains(&directory) {
                state.noted.entry(directory).or_default();
            }
        } else {
            state.pending_reads.entry(generation).or_default().insert(directory);
        }
    }

    pub(crate) fn note_edit(&self, config: &Config, environment: &TurnEnvironment, file: &AbsolutePathBuf) {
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
        if state.scope.as_ref().is_some_and(|scope| scope.owner != NestedOwner::capture(environment)) {
            return;
        }
        if is_guidance {
            // The session itself changed what the lookup finds here.
            Arc::make_mut(&mut state.known).remove(&directory);
            state.noted.entry(directory).or_default();
        } else if !state.known.contains(&directory) {
            state.noted.entry(directory).or_default().edited.insert(file.clone());
        }
    }

    /// History was replaced. A directory without instructions may be looked up
    /// again; the instructions still tracked are given again with the new context.
    pub(crate) fn context_replaced(&self) {
        self.state().known = Arc::default();
    }

    /// Take over the directories whose instructions a saved context contains.
    pub(crate) fn restore(&self, directories: impl IntoIterator<Item = AbsolutePathBuf>) {
        let mut state = self.state();
        state.known = Arc::default();
        for directory in directories {
            state.noted.entry(directory).or_default().given = true;
        }
    }

    /// Runs under the refresh gate of the root instructions.
    pub(crate) async fn refresh(
        &self,
        config: &Config,
        scope: Arc<NestedScope>,
        same_scope: bool,
        generation: u64,
    ) -> NestedObservation {
        let (noted, mut known, batches, mut let_go) = {
            let mut state = self.state();
            if !same_scope || !state.scope.as_ref().is_some_and(|previous| previous.same_scope(&scope)) {
                state.lookup_again();
            }
            if let Some(pending) = state.pending_patches.remove(&scope.owner) {
                for directory in pending {
                    state.noted.entry(directory).or_default().patch = true;
                }
            }
            state.pending_patches.clear();
            state.scope = Some(Arc::clone(&scope));
            // A changed workspace gets a new generation. Keep deferred reads
            // scoped until this refresh commits, including across a timeout.
            state.pending_reads.retain(|key, _| *key >= generation);
            let mut noted = state.noted.clone();
            if let Some(pending) = state.pending_reads.get(&generation) {
                for directory in pending {
                    noted.entry(directory.clone()).or_default();
                }
            }
            if noted.is_empty() && state.batches.is_empty() {
                return NestedObservation {
                    model: Arc::default(),
                    scope: Some(scope),
                    known: Arc::default(),
                };
            }
            (noted, state.known.as_ref().clone(), state.batches.clone(), state.let_go.clone())
        };
        let names = owned_candidate_filenames(config);
        let filesystem = scope.filesystem.as_ref();
        let mut next = Vec::with_capacity(batches.len() + 1);
        // The historical cache avoids repeat discovery on reads. Only this
        // refresh's lookups can establish coverage for an authored patch.
        let mut observed = HashSet::new();
        for batch in &batches {
            observed.extend(batch.directories.iter().cloned());
            known.extend(batch.directories.iter().cloned());
            let found = find_candidates(filesystem, &names, &batch.directories).await;
            next.push(Arc::new(
                self.load(config, &scope, batch.directories.clone(), found, &HashSet::new(), Some(batch)).await,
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
                if (note.patch || !known.contains(&directory)) && observed.insert(directory.clone()) {
                    settled.insert(directory.clone());
                    unknown.push(directory);
                }
            }
            settled.insert(directory.clone());
        }
        let mut edited = Vec::new();
        let (batch, aliases) = self.look_up(config, &scope, &names, unknown, &given, &next).await;
        if let Some(batch) = batch {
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
        let unverified = next.iter().flat_map(|batch| batch.unverified.iter().cloned())
            .collect::<HashSet<_>>();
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
                        &scope.owner.environment_id, &scope.cwd, path, source.read.original_bytes,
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
            refresh_timed_out: false,
        };
        let mut state = self.state();
        state.noted.retain(|directory, _| !noted.contains_key(directory));
        if let Some(pending) = state.pending_reads.get_mut(&generation) {
            pending.retain(|directory| !noted.contains_key(directory));
        }
        let updated = Arc::make_mut(&mut state.known);
        updated.extend(next.iter().flat_map(|batch| batch.directories.iter().cloned()));
        updated.extend(settled);
        state.batches = next;
        observed.retain(|directory| !unverified.contains(directory));
        for (alias, source) in aliases {
            if unverified.contains(&source) {
                observed.remove(&alias);
            }
        }
        state.let_go = let_go;
        NestedObservation {
            model: Arc::new(current),
            scope: Some(scope),
            known: Arc::new(observed),
        }
    }

    async fn look_up(
        &self,
        config: &Config,
        scope: &NestedScope,
        names: &[String],
        directories: Vec<AbsolutePathBuf>,
        given: &HashSet<AbsolutePathBuf>,
        batches: &[Arc<Batch>],
    ) -> (Option<Batch>, Vec<(AbsolutePathBuf, AbsolutePathBuf)>) {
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
        let mut files = None;
        let mut aliases = Vec::new();
        let mut found_in = Vec::new();
        let mut candidates = Vec::new();
        let mut failed = HashSet::new();
        for (directory, found) in searches {
            match found {
                Ok(None) if given.contains(&directory) => found_in.push(directory),
                Ok(None) => {}
                Ok(Some(candidate)) => {
                    let files = if let Some(files) = &mut files {
                        files
                    } else {
                        let mut known = HashMap::new();
                        for source in batches.iter().flat_map(|batch| &batch.sources) {
                            if let Some(directory) = &source.candidate.lookup_directory {
                                known.entry(candidate_identity(filesystem, &source.candidate).await)
                                    .or_insert_with(|| directory.clone());
                            }
                        }
                        files.insert(known)
                    };
                    let identity = candidate_identity(filesystem, &candidate).await;
                    match files.entry(identity) {
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(directory.clone());
                            found_in.push(directory);
                            candidates.push(candidate);
                        }
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            // A deduplicated spelling shares the source's read
                            // result, not just the fact that lookup found a file.
                            aliases.push((directory, entry.get().clone()));
                        }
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
            return (None, aliases);
        }
        (Some(self.load(config, scope, found_in, Ok(candidates), &failed, None).await), aliases)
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
        let discovered = found.is_ok();
        let mut candidates = found.as_ref().ok().into_iter().flatten()
            .filter_map(|candidate| Some((candidate.lookup_directory.clone()?, candidate.path.clone())))
            .collect::<BTreeMap<_, _>>();
        let load = Box::pin(load_project_instructions_with_fallback(
            config,
            None,
            ProjectInstructionsDiscovery {
                workspace: Some(EnvironmentProjectInstructionsDiscovery {
                    environment_id: scope.owner.environment_id.clone(),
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
        if !discovered {
            candidates.extend(load.retained_sources.iter().filter_map(|source| {
                Some((source.candidate.lookup_directory.clone()?, source.candidate.path.clone()))
            }));
        }
        let unread = load.unread_sources.iter().map(|source| source.path.as_str()).collect::<HashSet<_>>();
        let unverified = directories.iter().filter(|directory| {
            !discovered
                || failed.contains(*directory)
                || candidates
                    .get(*directory)
                    .is_some_and(|path| unread.contains(path.inferred_native_path_string().as_str()))
        }).cloned().collect::<HashSet<_>>();
        let mut texts: HashMap<_, VecDeque<_>> = HashMap::new();
        let mut omission_notice = None;
        for entry in &loaded.entries {
            match &entry.provenance {
                InstructionProvenance::Project { source_path, .. } => {
                    let header = project_instruction_source_header(source_path);
                    texts.entry(source_path.clone()).or_default()
                        .push_back(format!("{header}{}", entry.contents));
                }
                InstructionProvenance::Internal => omission_notice = Some(entry.contents.clone()),
            }
        }
        // Different lookup directories can intentionally select the same fallback
        // source. Associate each retained body with the directory that selected it.
        let mut scoped_texts = load.retained_sources.iter().filter_map(|source| {
            let directory = source.candidate.lookup_directory.clone()?;
            let text = texts.get_mut(&source.candidate.path)?.pop_front()?;
            Some((directory, text))
        }).collect::<BTreeMap<_, _>>();
        let documents = directories
            .iter()
            .filter_map(|directory| {
                let candidate = candidates.get(directory);
                let text = match (scoped_texts.remove(directory), unverified.contains(directory)) {
                    (Some(text), true) => format!("{}\n{RETAINED_GUIDANCE}\n\n{text}", instruction_recovery(LOOKUP_FAILED)),
                    (Some(text), false) => text,
                    (None, true) => instruction_recovery(LOOKUP_FAILED),
                    // Found, but empty or beyond the size limit. One notice names
                    // every omitted file of the batch.
                    (None, false) if candidate.is_some() => omission_notice.take()?,
                    (None, false) => return None,
                };
                Some(NestedAgentsMdDocument { directory: native_directory(directory), text })
            })
            .collect();
        Batch { directories, loaded, sources: load.retained_sources, documents, unverified }
    }
}

async fn candidate_identity(
    filesystem: &dyn ExecutorFileSystem,
    candidate: &ProjectDocCandidate,
) -> (PathUri, PathUri) {
    let lookup_directory = candidate.lookup_directory.as_ref()
        .map(PathUri::from_abs_path)
        .or_else(|| candidate.path.parent())
        .unwrap_or_else(|| candidate.path.clone());
    let resolve = |path: PathUri| async move {
        filesystem.canonicalize(&path).await.unwrap_or(path)
    };
    futures::join!(resolve(lookup_directory), resolve(candidate.path.clone()))
}

fn native_directory(directory: &AbsolutePathBuf) -> String {
    directory.display().to_string()
}