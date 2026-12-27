use crate::agents_md::AgentsMdFreshness;
use crate::agents_md::LoadedAgentsMd;
use crate::agents_md::NestedGuidance;
use crate::agents_md::NestedObservation;
use crate::agents_md::RepositoryStableContextBundle;
use crate::agents_md::discover_project_instructions_with_markers;
use crate::agents_md::effective_project_root_markers;
use crate::agents_md::load_project_instructions_with_fallback;
use crate::agents_md::nonempty_user_instructions;
use crate::agents_md::unread_sources_notice;
use crate::config::Config;
use crate::environment_selection::ThreadEnvironments;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_config::ConfigLayerStack;
use codex_conversation::context::world_state::NestedAgentsMdState;
use crate::session::turn_context::TurnEnvironment;
use codex_extension_api::UserInstructions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;

const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Shorter than the whole refresh: a stalled nested lookup is tried again at
/// the next request and must not take the root instructions down with it.
const NESTED_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Owns the inputs and cached result of AGENTS.md discovery for a session.
pub(crate) struct AgentsMdManager {
    user_instructions: Option<UserInstructions>,
    omission_recovery: Option<crate::agents_md::ProjectDocOmissionRecovery>,
    nested: NestedGuidance,
    refresh_gate: Semaphore,
    cache: Mutex<AgentsMdCache>,
    project_root_markers_cache: StdMutex<Option<ProjectRootMarkersCacheEntry>>,
}

struct ProjectRootMarkersCacheEntry {
    config_layer_stack: Arc<ConfigLayerStack>,
    markers: Arc<[String]>,
}

#[derive(Default)]
struct AgentsMdCache {
    key: Option<AgentsMdCacheKey>,
    complete: bool,
    loaded: Option<Arc<LoadedAgentsMd>>,
    retained_sources: Vec<crate::agents_md::RetainedProjectDoc>,
    stable_context: Option<RepositoryStableContextBundle>,
    recovered_snapshot: Option<serde_json::Value>,
    nested: NestedObservation,
}

#[derive(Clone)]
pub(crate) struct AgentsMdObservation {
    pub(crate) loaded: Option<Arc<LoadedAgentsMd>>,
    pub(crate) stable_context: Option<RepositoryStableContextBundle>,
    pub(crate) freshness: AgentsMdFreshness,
    pub(crate) unread_sources_notice: Option<Arc<str>>,
    pub(crate) nested: NestedObservation,
}

#[derive(Clone, Debug, PartialEq)]
struct AgentsMdEnvironmentKey {
    cwd: AbsolutePathBuf,
    owner_id: String,
    environment_id: String,
    environment_identity: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct AgentsMdCacheKey {
    active_cwd: PathUri,
    environment_generation: u64,
    ready: Option<AgentsMdEnvironmentKey>,
    starting_cwd: Option<AbsolutePathBuf>,
    project_doc_max_bytes: usize,
    fallback_filenames: Vec<String>,
    project_root_markers: Vec<String>,
}

impl AgentsMdCacheKey {
    /// Persist scope evidence, not process-local Arc addresses. A resumed
    /// aggregate without matching evidence remains an opaque original-scope
    /// fallback; it must not seed the current environment's source cache.
    fn persisted_scope(&self) -> serde_json::Value {
        // Keep the existing persisted shape readable without making these
        // serialized scopes execution selectors.
        let ready = self.ready.iter().map(|workspace| {
            (
                serde_json::json!({
                    "environment_id": workspace.environment_id,
                    "cwd": PathUri::from_abs_path(&workspace.cwd),
                }),
                &workspace.owner_id,
            )
        });
        let starting = self.starting_cwd.iter().map(|cwd| {
            serde_json::json!({
                "environment_id": codex_exec_server::LOCAL_ENVIRONMENT_ID,
                "cwd": PathUri::from_abs_path(cwd),
            })
        });
        serde_json::json!({
            "version": 1,
            "active_cwd": self.active_cwd,
            "environment_generation": self.environment_generation,
            "ready_environments": ready.collect::<Vec<_>>(),
            "starting_environments": starting.collect::<Vec<_>>(),
            "project_doc_max_bytes": self.project_doc_max_bytes,
            "fallback_filenames": self.fallback_filenames,
            "project_root_markers": self.project_root_markers,
        })
    }

    fn capture_with_markers(
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
        project_root_markers: &[String],
    ) -> Self {
        Self {
            active_cwd: PathUri::from_abs_path(&config.cwd),
            environment_generation: environments.generation,
            ready: environments.primary().map(|environment| AgentsMdEnvironmentKey {
                cwd: environment.native_cwd().clone(),
                owner_id: environment.owner_id(),
                environment_id: environment.environment_id.clone(),
                environment_identity: Arc::as_ptr(&environment.environment).cast::<()>() as usize,
            }),
            starting_cwd: environments.starting().map(|workspace| workspace.cwd.clone()),
            project_doc_max_bytes: config.project_doc_max_bytes,
            fallback_filenames: config.project_doc_fallback_filenames.clone(),
            project_root_markers: project_root_markers.to_vec(),
        }
    }
}

impl AgentsMdCache {
    fn unverified_recovery_observation(&self, freshness: AgentsMdFreshness) -> AgentsMdObservation {
        let loaded = self
            .loaded
            .as_ref()
            .map(|loaded| Arc::new(loaded.without_unverified_omission_receipts()));
        let stable_context = loaded.as_ref().zip(self.key.as_ref()).map(|(loaded, key)| {
            let mut bundle = loaded.stable_context_bundle(&key.active_cwd);
            bundle.source_snapshot = self
                .stable_context
                .as_ref()
                .and_then(|previous| previous.source_snapshot.clone());
            bundle
        });
        AgentsMdObservation {
            loaded,
            stable_context,
            freshness,
            unread_sources_notice: None,
            nested: self.nested.without_coverage(),
        }
    }

    fn cached_observation(&self, freshness: AgentsMdFreshness) -> AgentsMdObservation {
        AgentsMdObservation {
            loaded: self.loaded.clone(),
            stable_context: self
                .stable_context
                .as_ref()
                .map(RepositoryStableContextBundle::as_cached),
            freshness,
            unread_sources_notice: None,
            nested: self.nested.clone(),
        }
    }
}

impl AgentsMdManager {
    pub(crate) fn new(user_instructions: Option<UserInstructions>) -> Self {
        Self {
            omission_recovery: None,
            nested: NestedGuidance::default(),
            user_instructions: nonempty_user_instructions(user_instructions),
            refresh_gate: Semaphore::new(1),
            cache: Mutex::new(AgentsMdCache::default()),
            project_root_markers_cache: StdMutex::new(None),
        }
    }

    pub(crate) fn with_thread_id(mut self, thread_id: String) -> Self {
        self.nested = NestedGuidance::with_thread_id(thread_id.clone());
        self.omission_recovery = Some(crate::agents_md::ProjectDocOmissionRecovery::new(thread_id));
        self
    }

    pub(crate) async fn restore_accepted_sources(
        &self,
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
        value: &serde_json::Value,
    ) {
        let Some((loaded, sources)) =
            LoadedAgentsMd::restore_project_sources(value, config, self.user_instructions.clone())
        else {
            return;
        };
        let _permit = self.refresh_gate.acquire().await;
        let key = AgentsMdCacheKey::capture_with_markers(
            config,
            environments,
            &self.project_root_markers(config),
        );
        if value.get("observation_scope") != Some(&key.persisted_scope()) {
            return;
        }
        let mut cache = self.cache.lock().await;
        // A resumed rollout is fallback evidence, not a replacement for the
        // instructions already loaded by this session.
        if cache.complete {
            return;
        }
        let mut bundle = loaded.stable_context_bundle(&key.active_cwd);
        bundle.source_snapshot = Some(Arc::new(value.clone()));
        cache.key = Some(key);
        cache.loaded = Some(Arc::new(loaded));
        cache.retained_sources = sources;
        cache.stable_context = Some(bundle);
    }

    pub(crate) async fn restore_repository_snapshot(
        &self,
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
        snapshot: &serde_json::Value,
    ) {
        if let Some(sources) = snapshot.get("source_snapshot") {
            self.restore_accepted_sources(config, environments, sources)
                .await;
        }
        self.cache.lock().await.recovered_snapshot = Some(snapshot.clone());
    }

    pub(crate) async fn recovered_snapshot(&self) -> Option<serde_json::Value> {
        self.cache.lock().await.recovered_snapshot.clone()
    }

    fn project_root_markers(&self, config: &Config) -> Arc<[String]> {
        {
            let cache = self
                .project_root_markers_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = cache.as_ref()
                && Arc::ptr_eq(&cached.config_layer_stack, &config.config_layer_stack)
            {
                return Arc::clone(&cached.markers);
            }
        }

        // Config merging and invalid-marker diagnostics don't need the cache
        // mutex; the immutable stack identifies exactly which result can win.
        let markers: Arc<[String]> = effective_project_root_markers(config).into();
        let mut cache = self
            .project_root_markers_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.as_ref()
            && Arc::ptr_eq(&cached.config_layer_stack, &config.config_layer_stack)
        {
            return Arc::clone(&cached.markers);
        }
        let previous = cache.replace(ProjectRootMarkersCacheEntry {
            config_layer_stack: config.config_layer_stack.clone(),
            markers: Arc::clone(&markers),
        });
        drop(cache);
        drop(previous);
        markers
    }

    pub(crate) async fn refresh(
        &self,
        config: &Arc<Config>,
        environments: &TurnEnvironmentSnapshot,
    ) {
        let _ = self.refresh_and_observe_shared(config, environments).await;
    }

    pub(crate) async fn refresh_and_observe_shared(
        &self,
        config: &Arc<Config>,
        environments: &TurnEnvironmentSnapshot,
    ) -> AgentsMdObservation {
        let refresh = async {
            let _permit = self.refresh_gate.acquire().await.ok()?;
            Some(
                self.refresh_with_gate_held(Arc::clone(config), environments)
                    .await,
            )
        };
        match tokio::time::timeout(REFRESH_TIMEOUT, refresh).await {
            Ok(Some(observation)) => observation,
            _ => self.scoped_fallback(config, environments),
        }
    }

    pub(crate) async fn refresh_for_step<T, F>(
        &self,
        config: &Arc<Config>,
        environments: &ThreadEnvironments,
        prepare: impl FnOnce(TurnEnvironmentSnapshot) -> F,
    ) -> (TurnEnvironmentSnapshot, AgentsMdObservation, T)
    where
        F: std::future::Future<Output = T>,
    {
        let deadline = tokio::time::Instant::now() + REFRESH_TIMEOUT;
        let capture = async {
            let permit = self.refresh_gate.acquire().await.ok()?;
            let snapshot = environments.snapshot().await;
            Some((snapshot, permit))
        };
        let (snapshot, permit) = match tokio::time::timeout_at(deadline, capture).await {
            Ok(Some((snapshot, permit))) => (snapshot, Some(permit)),
            _ => {
                // Capture ready identities without awaiting a stalled resolver.
                (environments.snapshot().await, None)
            }
        };
        let refresh = Box::pin(async {
            if let Some(_permit) = permit
                && let Ok(observation) = tokio::time::timeout_at(
                    deadline,
                    self.refresh_with_gate_held(Arc::clone(config), &snapshot),
                )
                .await
            {
                return observation;
            }
            // Preparation already uses this snapshot; even a timeout must not switch scopes.
            self.scoped_fallback(config, &snapshot)
        });
        // Do not short-circuit instruction refresh when preparation returns an error, or keep
        // the refresh gate held while waiting for preparation after instructions are ready.
        let (observation, prepared) = tokio::join!(refresh, Box::pin(prepare(snapshot.clone())));
        (snapshot, observation, prepared)
    }

    fn scoped_fallback(
        &self,
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
    ) -> AgentsMdObservation {
        let key = AgentsMdCacheKey::capture_with_markers(
            config,
            environments,
            &self.project_root_markers(config),
        );
        if let Ok(cache) = self.cache.try_lock()
            && cache.key.as_ref() == Some(&key)
        {
            return cache.unverified_recovery_observation(AgentsMdFreshness::CachedFallback);
        }
        let loaded = self.user_instructions.as_ref().map(|instructions| {
            Arc::new(LoadedAgentsMd::new_user(
                instructions.text.clone(),
                instructions.source.clone(),
            ))
        });
        let stable_context = loaded
            .as_ref()
            .map(|loaded| loaded.stable_context_bundle(&key.active_cwd));
        AgentsMdObservation {
            loaded,
            stable_context,
            freshness: AgentsMdFreshness::IncompleteRead,
            unread_sources_notice: None,
            nested: NestedObservation::default(),
        }
    }

    async fn refresh_with_gate_held(
        &self,
        config: Arc<Config>,
        environments: &TurnEnvironmentSnapshot,
    ) -> AgentsMdObservation {
        let project_root_markers = self.project_root_markers(config.as_ref());
        let key = AgentsMdCacheKey::capture_with_markers(
            config.as_ref(),
            environments,
            project_root_markers.as_ref(),
        );
        let mut discovery = discover_project_instructions_with_markers(
            Arc::clone(&config),
            environments,
            project_root_markers.as_ref(),
        )
        .await;
        let previous_nested = {
            let cache = self.cache.lock().await;
            (cache.key.as_ref() == Some(&key)).then(|| cache.nested.clone())
        };
        let nested = if let Some(scope) = discovery.nested_scope.take() {
            let scope = Arc::new(scope);
            let refresh = self.nested.refresh(
                config.as_ref(),
                Arc::clone(&scope),
                previous_nested.is_some(),
                environments.generation,
            );
            match tokio::time::timeout(NESTED_REFRESH_TIMEOUT, refresh).await {
                Ok(observation) => observation,
                Err(_) => {
                    tracing::warn!("nested AGENTS.md lookup did not finish before the request");
                    // A timed-out refresh may retain the prior text, but
                    // cannot attest that this request observed current guidance.
                    NestedObservation::unobserved(scope, previous_nested.as_ref())
                }
            }
        } else {
            previous_nested
                .map(|previous| previous.without_coverage())
                .unwrap_or_default()
        };
        // Metadata is discovery evidence, not a content identity: editors can
        // preserve size and mtime. Reread instruction bytes at every sampling
        // boundary so same-scope edits, additions and removals become visible.
        let previous = {
            let cache = self.cache.lock().await;
            (cache.key.as_ref() == Some(&key))
                .then(|| {
                    cache
                        .loaded
                        .clone()
                        .map(|loaded| (loaded, cache.retained_sources.clone()))
                })
                .flatten()
        };
        let load = load_project_instructions_with_fallback(
            config.as_ref(),
            self.user_instructions.clone(),
            discovery,
            self.omission_recovery.as_ref(),
            previous
                .as_ref()
                .map(|(loaded, sources)| (loaded.as_ref(), sources.as_slice())),
        )
        .await;
        let unread_sources_notice =
            unread_sources_notice(config.as_ref(), self.omission_recovery.as_ref(), &load.unread_sources)
                .await;
        let mut cache = self.cache.lock().await;
        cache.complete = load.complete;
        cache.nested = nested;
        let freshness = if load.complete {
            cache.recovered_snapshot = None;
            AgentsMdFreshness::Refreshed
        } else if previous.is_some() {
            AgentsMdFreshness::CachedFallback
        } else {
            AgentsMdFreshness::IncompleteRead
        };
        let loaded = load.loaded;
        let semantically_unchanged = cache.key.as_ref() == Some(&key)
            && match (cache.loaded.as_ref(), loaded.as_ref()) {
                (Some(current), Some(candidate)) => current.as_ref() == candidate,
                (None, None) => true,
                _ => false,
            };
        let scope = key.persisted_scope();
        let snapshot_unchanged = semantically_unchanged
            && cache.retained_sources == load.retained_sources
            && cache.stable_context.as_ref().and_then(|bundle| bundle.source_snapshot.as_deref())
                .and_then(|snapshot| snapshot.get("observation_scope")) == Some(&scope);
        let source_snapshot = if snapshot_unchanged {
            cache.stable_context.as_ref().and_then(|bundle| bundle.source_snapshot.clone())
        } else {
            loaded.as_ref().map(|loaded| {
                let mut snapshot =
                    loaded.accepted_project_sources(&key.active_cwd, &load.retained_sources);
                snapshot["observation_scope"] = scope;
                Arc::new(snapshot)
            })
        };
        cache.retained_sources = load.retained_sources;
        if !semantically_unchanged {
            let loaded = loaded.map(Arc::new);
            let mut stable_context = loaded
                .as_deref()
                .map(|loaded| loaded.stable_context_bundle(&key.active_cwd));
            if let (Some(previous), Some(current)) =
                (cache.stable_context.as_ref(), stable_context.as_mut())
            {
                if previous.identity == current.identity {
                    *current = previous.as_cached();
                } else if previous.rendered == current.rendered {
                    current.semantic_replacement = true;
                }
            }
            cache.key = Some(key);
            cache.loaded = loaded;
            cache.stable_context = stable_context;
            if let Some(bundle) = cache.stable_context.as_mut() {
                bundle.source_snapshot = source_snapshot;
            }
            return AgentsMdObservation {
                loaded: cache.loaded.clone(),
                stable_context: cache.stable_context.clone(),
                freshness,
                unread_sources_notice,
                nested: cache.nested.clone(),
            };
        }
        if let Some(bundle) = cache.stable_context.as_mut() {
            bundle.source_snapshot = source_snapshot;
        }
        AgentsMdObservation {
            unread_sources_notice,
            ..cache.cached_observation(freshness)
        }
    }

    pub(crate) async fn get_loaded(&self) -> Option<Arc<LoadedAgentsMd>> {
        self.get_cached_observation().await.loaded
    }

    /// Returns the published cache without claiming that it was refreshed for this consumer.
    pub(crate) async fn get_cached_observation(&self) -> AgentsMdObservation {
        let verified = crate::agents_md::ProjectDocOmissionRecovery::verified_manifest_notice(
            self.omission_recovery.as_ref(),
        )
        .await;
        let cache = self.cache.lock().await;
        if cache
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.has_unverified_omission_receipt(verified.as_deref()))
        {
            return cache.unverified_recovery_observation(AgentsMdFreshness::CachedFallback);
        }
        cache.cached_observation(AgentsMdFreshness::CachedFallback)
    }

    pub(crate) async fn check_nested_patch(
        &self,
        config: &Config,
        environment: &TurnEnvironment,
        observed: &NestedObservation,
        paths: &[PathUri],
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<(), crate::FunctionCallError> {
        self.nested
            .check_patch(config, environment, observed, paths, cancellation, || self.project_root_markers(config))
            .await
    }

    /// Note a file that read_file delivered from the session's environment.
    pub(crate) fn note_read(
        &self,
        config: &Config,
        environments: &TurnEnvironmentSnapshot,
        environment_id: &str,
        path: &str,
    ) {
        if config.project_doc_max_bytes == 0 {
            return;
        }
        // A read-only tool can finish startup without changing its frozen
        // sampling snapshot. Do not wait again or consult a newer workspace.
        let primary = environments.primary();
        let local_read = match primary {
            Some(environment) => environment.environment_id == environment_id,
            None => environments.starting().is_some()
                && environment_id == codex_exec_server::LOCAL_ENVIRONMENT_ID,
        };
        if local_read && let Ok(path) = AbsolutePathBuf::from_absolute_path_checked(path) {
            self.nested.note_read(environments.generation, primary, &path);
        }
    }

    /// Note the files that a patch changed, relative to the patch's directory.
    pub(crate) fn note_edits<'a>(
        &self,
        config: &Config,
        environment: &TurnEnvironment,
        paths: impl Iterator<Item = &'a std::path::Path>,
    ) {
        if config.project_doc_max_bytes > 0 {
            for path in paths {
                self.nested.note_edit(config, environment, &environment.native_cwd().join(path));
            }
        }
    }

    pub(crate) fn context_replaced(&self) {
        self.nested.context_replaced();
    }

    /// The saved context names the nested directories it contains guidance for.
    pub(crate) fn restore_nested(&self, snapshot: Option<&serde_json::Value>) {
        self.nested.restore(
            snapshot
                .map(NestedAgentsMdState::given_directories)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|path| AbsolutePathBuf::from_absolute_path_checked(path).ok()),
        );
    }

    pub(crate) fn user_instructions(&self) -> Option<UserInstructions> {
        self.user_instructions.clone()
    }
}
