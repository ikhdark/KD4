use super::cache::ModelsCacheManager;
use crate::ModelsManagerConfig;
use crate::collaboration_mode_presets::builtin_collaboration_mode_presets;
use crate::model_info;
use codex_http_client::HttpClientFactory;
use codex_login::AuthManager;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::RwLock;
use tokio::sync::TryLockError;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::Instrument as _;
use tracing::error;
use tracing::info;

const MODEL_CACHE_FILE: &str = "models_cache.json";
const DEFAULT_MODEL_CACHE_TTL: Duration = Duration::from_secs(300);
const MODEL_REFRESH_FAILURE_COOLDOWN: Duration = Duration::from_secs(1);

/// Remote endpoint used by the OpenAI-compatible model manager.
///
/// Implementations own provider-specific auth and transport details. The model
/// manager owns refresh policy, cache behavior, and catalog merging; it calls
/// this endpoint only when it decides a remote refresh should happen.
pub trait ModelsEndpointClient: fmt::Debug + Send + Sync {
    /// Provider discovery has authoritative membership and does not require Codex auth.
    fn has_authoritative_catalog(&self) -> bool {
        false
    }

    /// Returns whether this provider can authenticate command-scoped requests.
    fn has_command_auth(&self) -> bool;

    /// Returns whether the currently resolved auth can use Codex backend-only models.
    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool>;

    /// Fetches the latest remote model catalog and optional ETag.
    fn list_models<'a>(
        &'a self,
        client_version: &'a str,
        http_client_factory: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<(Vec<ModelInfo>, Option<String>)>>;

    fn list_models_conditional<'a>(
        &'a self,
        client_version: &'a str,
        http_client_factory: HttpClientFactory,
        _etag: Option<&'a str>,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsFetchResult>> {
        Box::pin(async move {
            let (models, etag) = self
                .list_models(client_version, http_client_factory)
                .await?;
            Ok(ModelsFetchResult::Modified { models, etag })
        })
    }
    /// Freeze and validate request credentials against this cache identity before
    /// dispatch, including the representation associated with a conditional ETag.
    /// Static endpoint implementations can use the default; mutable auth adapters
    /// must override this operation using the credentials actually sent.
    fn list_models_for_identity<'a>(
        &'a self,
        client_version: &'a str,
        http_client_factory: HttpClientFactory,
        etag: Option<&'a str>,
        _expected_identity: &'a str,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsFetchResult>> {
        self.list_models_conditional(client_version, http_client_factory, etag)
    }
}

pub type ModelsEndpointFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug)]
pub enum ModelsFetchResult {
    Modified {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
    NotModified,
}

/// Strategy for refreshing available models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshStrategy {
    /// Always revalidate over the network, using the current ETag when available.
    /// A `Not Modified` response retains the current catalog and renews its cache TTL.
    Online,
    /// Only use cached data, never fetch from the network.
    Offline,
    /// Use cache if available and fresh, otherwise fetch from the network.
    OnlineIfUncached,
}

impl RefreshStrategy {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::OnlineIfUncached => "online_if_uncached",
        }
    }
}

impl fmt::Display for RefreshStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

type SharedModelsEndpointClient = Arc<dyn ModelsEndpointClient>;

/// Resolves the complete provider/auth/account identity used by the disk cache.
///
/// The resolver is evaluated for every cache operation so an account or
/// workspace switch cannot keep using the identity captured at construction.
pub type ModelsCacheIdentity = Arc<dyn Fn() -> String + Send + Sync>;

/// Shared demand signal and first-refresh gate for model catalog consumers.
#[derive(Debug)]
pub struct ModelCatalogActivity {
    activated: watch::Sender<bool>,
    initial_refresh_deadline: Mutex<Option<Instant>>,
    initial_refresh_ready: watch::Sender<bool>,
}

impl ModelCatalogActivity {
    fn new() -> Self {
        Self {
            activated: watch::channel(false).0,
            initial_refresh_deadline: Mutex::new(None),
            initial_refresh_ready: watch::channel(true).0,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.activated.subscribe()
    }

    pub fn arm_initial_refresh(&self, deadline: Instant) {
        self.initial_refresh_ready.send_replace(false);
        *self
            .initial_refresh_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(deadline);
    }

    pub fn finish_initial_refresh(&self) {
        *self
            .initial_refresh_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.initial_refresh_ready.send_replace(true);
    }

    fn initial_refresh_wait_is_due(&self) -> bool {
        self.initial_refresh_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    async fn note_activity(&self) {
        self.activated.send_replace(true);
        if !self.initial_refresh_wait_is_due() {
            return;
        }
        let mut ready = self.initial_refresh_ready.subscribe();
        loop {
            let initial_refresh_is_ready = *ready.borrow_and_update();
            if initial_refresh_is_ready || ready.changed().await.is_err() {
                return;
            }
        }
    }

    fn note_activity_without_waiting(&self) {
        self.activated.send_replace(true);
    }
}

/// Coordinates model discovery plus cached metadata on disk.
pub trait ModelsManager: fmt::Debug + Send + Sync {
    /// Opaque current identity for binding consumer snapshots and continuations.
    fn catalog_identity(&self) -> Option<String> {
        None
    }
    /// Return the shared demand signal used by background catalog refresh.
    fn model_catalog_activity(&self) -> Arc<ModelCatalogActivity>;

    /// Force the online refresh used by the periodic background worker without
    /// recursively entering the consumer activity gate.
    fn refresh_models_for_background(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<()>>;

    /// List all available models, refreshing according to the specified strategy.
    ///
    /// Returns model presets sorted by priority and filtered by auth mode and visibility.
    fn list_models(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Vec<ModelPreset>>> {
        Box::pin(
            async move {
                let catalog = self
                    .raw_model_catalog(refresh_strategy, http_client_factory)
                    .await?;
                Ok(self.build_available_models(catalog.models))
            }
            .instrument(tracing::info_span!(
                "list_models",
                refresh_strategy = %refresh_strategy
            )),
        )
    }

    /// List models through a shared immutable snapshot.
    fn list_models_shared(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Arc<Vec<ModelPreset>>>> {
        Box::pin(async move {
            Ok(Arc::new(
                self.list_models(refresh_strategy, http_client_factory)
                    .await?,
            ))
        })
    }

    /// Resolve a model descriptor and picker projection from one catalog after applying
    /// the requested refresh strategy. A failed refresh returns the current scoped pair
    /// and its error, so callers can choose whether to continue without mixing catalogs.
    fn get_model_info_and_available_models<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'a, ModelCatalogSelection>;

    /// Return the active raw model catalog, refreshing according to the specified strategy.
    fn raw_model_catalog(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<ModelsResponse>>;

    /// Return the current in-memory remote model catalog without refreshing or loading cache state.
    fn get_remote_models(&self) -> ModelsManagerFuture<'_, Vec<ModelInfo>>;

    /// Attempt to return the current in-memory remote model catalog without blocking.
    ///
    /// Returns an error if the internal lock cannot be acquired.
    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError>;

    /// Return the auth manager used for picker filtering.
    fn auth_manager(&self) -> Option<&AuthManager>;

    /// Build picker-ready presets from the active catalog snapshot.
    fn build_available_models(&self, remote_models: Vec<ModelInfo>) -> Vec<ModelPreset> {
        let uses_codex_backend = self
            .auth_manager()
            .is_some_and(AuthManager::current_auth_uses_codex_backend);
        build_available_models_for_auth(remote_models, uses_codex_backend)
    }

    /// List collaboration mode presets.
    ///
    /// Returns a static set of presets seeded with the configured model.
    fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask>;


    /// Attempt to return the current picker projection without copying it.
    fn try_list_models_shared(&self) -> Result<Arc<Vec<ModelPreset>>, TryLockError> {
        let remote_models = self.try_get_remote_models()?;
        Ok(Arc::new(self.build_available_models(remote_models)))
    }

    // todo(aibrahim): should be visible to core only and sent on session_configured event
    /// Get the model identifier to use, refreshing according to the specified strategy.
    ///
    /// If `model` is provided, preserves it unless the implementation supports and the policy
    /// allows provider fallback. Otherwise selects the default based on auth mode and available
    /// models.
    fn get_default_model<'a>(
        &'a self,
        model: &'a Option<String>,
        allow_provider_model_fallback: bool,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'a, CoreResult<String>> {
        Box::pin(
            async move {
                if let Some(model) = model.as_ref() {
                    return Ok(model.to_string());
                }
                let available_models = self
                    .list_models_shared(refresh_strategy, http_client_factory)
                    .await?;
                default_model_from_available(available_models.as_slice())
            }
            .instrument(tracing::info_span!(
                "get_default_model",
                model.provided = model.is_some(),
                allow_provider_model_fallback,
                refresh_strategy = %refresh_strategy
            )),
        )
    }

    // todo(aibrahim): look if we can tighten it to pub(crate)
    /// Look up model metadata, applying remote overrides and config adjustments.
    fn get_model_info<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
    ) -> ModelsManagerFuture<'a, ModelInfo> {
        Box::pin(
            async move {
                let remote_models = self.get_remote_models().await;
                construct_model_info_from_candidates(model, &remote_models, config).await
            }
            .instrument(tracing::info_span!("get_model_info", model = model)),
        )
    }

    /// Refresh models if the provided ETag differs from the cached ETag.
    ///
    /// Uses `Online` strategy to fetch latest models when ETags differ and resolves when the
    /// coalescing refresh worker reaches idle.
    fn notify_etag(
        self: Arc<Self>,
        etag: String,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'static, ()>;
}

pub type ModelsManagerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub struct ModelCatalogSelection {
    pub model_info: ModelInfo,
    pub available_models: Arc<Vec<ModelPreset>>,
    pub refresh_error: Option<CodexErr>,
}

/// Shared model manager handle used across runtime services.
pub type SharedModelsManager = Arc<dyn ModelsManager>;

fn build_available_models_for_auth(
    remote_models: Vec<ModelInfo>,
    uses_codex_backend: bool,
) -> Vec<ModelPreset> {
    let mut remote_models = normalize_model_catalog(remote_models);
    remote_models.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.slug.cmp(&b.slug))
    });
    if !uses_codex_backend {
        remote_models.retain(|model| model.supported_in_api);
    }
    finalize_available_models(remote_models.into_iter().map(Into::into).collect())
}

fn finalize_available_models(mut presets: Vec<ModelPreset>) -> Vec<ModelPreset> {
    ModelPreset::mark_default_by_picker_visibility(&mut presets);
    presets
}

#[derive(Debug)]
struct AvailableModelPresets {
    api: Arc<Vec<ModelPreset>>,
    codex: Arc<Vec<ModelPreset>>,
}

impl AvailableModelPresets {

    /// Project a manager snapshot whose capabilities and slug conflicts were checked at publication.
    fn from_normalized(remote_models: &[ModelInfo]) -> Self {
        let mut sorted_models: Vec<&ModelInfo> = remote_models.iter().collect();
        sorted_models.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.slug.cmp(&b.slug))
        });
        let mut api = Vec::with_capacity(sorted_models.len());
        let mut codex = Vec::with_capacity(sorted_models.len());
        for model in sorted_models {
            let supported_in_api = model.supported_in_api;
            let preset = ModelPreset::from(model);
            if supported_in_api {
                api.push(preset.clone());
            }
            codex.push(preset);
        }
        Self {
            api: Arc::new(finalize_available_models(api)),
            codex: Arc::new(finalize_available_models(codex)),
        }
    }

    fn for_auth(&self, uses_codex_backend: bool) -> Arc<Vec<ModelPreset>> {
        if uses_codex_backend {
            Arc::clone(&self.codex)
        } else {
            Arc::clone(&self.api)
        }
    }
}

/// OpenAI-compatible model manager backed by bundled models, cache, and `/models`.
#[derive(Debug)]
pub struct OpenAiModelsManager {
    state: RwLock<ModelState>,
    // Serialize cache loads and remote refreshes through publication and persistence.
    // Acquire before `state` or `etag_refresh`; readers do not need this gate.
    refresh_gate: tokio::sync::Mutex<Option<ModelsRefreshFailure>>,
    cache_manager: ModelsCacheManager,
    endpoint_client: SharedModelsEndpointClient,
    auth_manager: Option<Arc<AuthManager>>,
    // If both locks are needed, acquire `state` before `etag_refresh`. Never hold
    // `etag_refresh` across an await point.
    etag_refresh: Mutex<EtagRefreshState>,
    etag_refresh_idle: Notify,
    model_catalog_activity: Arc<ModelCatalogActivity>,
}

#[derive(Debug)]
struct ModelsRefreshFailure {
    identity: String,
    retry_at: Instant,
    error: Arc<CodexErr>,
}

#[derive(Debug)]
struct ModelState {
    remote_models: Vec<ModelInfo>,
    rejected_slugs: std::collections::BTreeSet<String>,
    available_models: AvailableModelPresets,
    etag: Option<String>,
    active_cache_identity: String,
    fresh_until: Option<Instant>,
}

impl ModelState {
    fn new(
        remote_models: Vec<ModelInfo>,
        etag: Option<String>,
        active_cache_identity: String,
    ) -> Self {
        let normalized = normalize_model_catalog_with_rejections(remote_models);
        let remote_models = normalized.models;
        let available_models = AvailableModelPresets::from_normalized(&remote_models);
        Self {
            remote_models,
            rejected_slugs: normalized.rejected_slugs,
            available_models,
            etag,
            active_cache_identity,
            fresh_until: None,
        }
    }

    fn select_model_info(&self, model: &str) -> Result<Option<ModelInfo>, ()> {
        select_model_info_with_rejections(model, &self.remote_models, &self.rejected_slugs)
            .map(|info| info.cloned())
    }

    fn replace_remote_models(&mut self, remote_models: Vec<ModelInfo>) {
        self.replace_catalog(normalize_model_catalog_with_rejections(remote_models));
    }

    fn replace_catalog(&mut self, normalized: NormalizedModelCatalog) {
        self.rejected_slugs = normalized.rejected_slugs;
        let remote_models = normalized.models;
        if self.remote_models == remote_models {
            return;
        }
        self.available_models = AvailableModelPresets::from_normalized(&remote_models);
        self.remote_models = remote_models;
    }

    fn reset_for_cache_identity(
        &mut self,
        cache_identity: String,
        has_authoritative_catalog: impl FnOnce() -> bool,
    ) -> bool {
        if self.active_cache_identity == cache_identity {
            return false;
        }

        let remote_models = if has_authoritative_catalog() {
            Vec::new()
        } else {
            load_bundled_models_or_panic()
        };
        self.replace_remote_models(remote_models);
        self.etag = None;
        self.fresh_until = None;
        self.active_cache_identity = cache_identity;
        true
    }
}

#[derive(Debug, Default)]
struct EtagRefreshState {
    generation: u64,
    active_etag: Option<String>,
    pending: Option<EtagRefreshNotice>,
    worker_running: bool,
    failed_hint: Option<(String, String, Instant)>,
}

#[derive(Debug)]
struct EtagRefreshNotice {
    generation: u64,
    etag: String,
    http_client_factory: HttpClientFactory,
}

struct EtagRefreshWorkerExitGuard {
    manager: Arc<OpenAiModelsManager>,
    armed: bool,
}

impl EtagRefreshWorkerExitGuard {
    fn new(manager: Arc<OpenAiModelsManager>) -> Self {
        Self {
            manager,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for EtagRefreshWorkerExitGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut state = self
            .manager
            .etag_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_etag = None;
        state.pending = None;
        state.worker_running = false;
        drop(state);
        self.manager.etag_refresh_idle.notify_waiters();
    }
}

/// Static model manager backed by an authoritative in-process catalog.
#[derive(Debug)]
pub struct StaticModelsManager {
    remote_models: Vec<ModelInfo>,
    rejected_slugs: std::collections::BTreeSet<String>,
    available_models: AvailableModelPresets,
    explicit_selection_required: bool,
    auth_manager: Option<Arc<AuthManager>>,
    model_catalog_activity: Arc<ModelCatalogActivity>,
}

impl OpenAiModelsManager {
    /// Construct an OpenAI-compatible remote model manager.
    pub fn new(
        codex_home: PathBuf,
        endpoint_client: Arc<dyn ModelsEndpointClient>,
        auth_manager: Option<Arc<AuthManager>>,
        cache_identity: ModelsCacheIdentity,
    ) -> Self {
        let cache_path = codex_home.join(MODEL_CACHE_FILE);
        let cache_manager =
            ModelsCacheManager::new(cache_path, DEFAULT_MODEL_CACHE_TTL, cache_identity);
        let active_cache_identity = cache_manager.current_identity();
        let remote_models = if endpoint_client.has_authoritative_catalog() {
            Vec::new()
        } else {
            load_bundled_models_or_panic()
        };
        Self {
            state: RwLock::new(ModelState::new(remote_models, None, active_cache_identity)),
            refresh_gate: tokio::sync::Mutex::new(None),
            cache_manager,
            endpoint_client,
            auth_manager,
            etag_refresh: Mutex::new(EtagRefreshState::default()),
            etag_refresh_idle: Notify::new(),
            model_catalog_activity: Arc::new(ModelCatalogActivity::new()),
        }
    }
}

impl StaticModelsManager {
    /// Construct a static model manager from an authoritative catalog.
    pub fn new(auth_manager: Option<Arc<AuthManager>>, model_catalog: ModelsResponse) -> Self {
        let normalized = normalize_model_catalog_with_rejections(model_catalog.models);
        let mut remote_models = normalized.models;
        // An authoritative catalog keeps the prompts it authors. One copied
        // from the bundled file has neither a base nor a template for local-policy
        // models. Only those promptless records take the local policy.
        for model in &mut remote_models {
            if model.base_instructions.is_empty()
                && model
                    .model_messages
                    .as_ref()
                    .is_none_or(|messages| messages.instructions_template.is_none())
            {
                crate::prompt_resolver::apply_prompt_policy(std::slice::from_mut(model));
            }
        }
        let available_models = AvailableModelPresets::from_normalized(&remote_models);
        Self {
            remote_models,
            available_models,
            explicit_selection_required: false,
            auth_manager,
            rejected_slugs: normalized.rejected_slugs,
            model_catalog_activity: Arc::new(ModelCatalogActivity::new()),
        }
    }

    /// Keep backend metadata without claiming that these models are available in
    /// the current account/region. An explicit catalog remains the authority for
    /// callers that can establish eligibility themselves.
    pub fn requiring_explicit_selection(mut self) -> Self {
        self.explicit_selection_required = true;
        for model in &mut self.remote_models {
            model.visibility = ModelVisibility::None;
        }
        self.available_models = AvailableModelPresets::from_normalized(&[]);
        self
    }
}

impl ModelsManager for OpenAiModelsManager {
    fn catalog_identity(&self) -> Option<String> {
        Some(self.cache_manager.current_identity())
    }
    fn model_catalog_activity(&self) -> Arc<ModelCatalogActivity> {
        Arc::clone(&self.model_catalog_activity)
    }

    fn refresh_models_for_background(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<()>> {
        Box::pin(async move {
            self.refresh_available_models(RefreshStrategy::Online, &http_client_factory)
                .await
        })
    }

    fn list_models(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Vec<ModelPreset>>> {
        Box::pin(async move {
            let models = self
                .list_models_shared(refresh_strategy, http_client_factory)
                .await?;
            Ok(models.as_ref().clone())
        })
    }

    fn list_models_shared(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Arc<Vec<ModelPreset>>>> {
        Box::pin(async move {
            self.note_catalog_activity(refresh_strategy).await;
            self.refresh_available_models(refresh_strategy, &http_client_factory)
                .await?;
            self.ensure_current_cache_identity().await;
            let uses_codex_backend = self
                .auth_manager()
                .is_some_and(AuthManager::current_auth_uses_codex_backend);
            Ok(self
                .state
                .read()
                .await
                .available_models
                .for_auth(uses_codex_backend))
        })
    }

    fn get_model_info_and_available_models<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'a, ModelCatalogSelection> {
        Box::pin(
            async move {
                self.note_catalog_activity(refresh_strategy).await;
                let refresh_error = self
                    .refresh_available_models(refresh_strategy, &http_client_factory)
                    .await
                    .err();
                loop {
                    let snapshot = {
                        let state = self.state.read().await;
                        let uses_codex_backend = self
                            .auth_manager()
                            .is_some_and(AuthManager::current_auth_uses_codex_backend);
                        self.cache_manager
                            .identity_is_current(&state.active_cache_identity)
                            .then(|| {
                                (
                                    state.active_cache_identity.clone(),
                                    state.select_model_info(model),
                                    state.available_models.for_auth(uses_codex_backend),
                                )
                            })
                    };
                    let Some((identity, selected, available_models)) = snapshot else {
                        self.ensure_current_cache_identity().await;
                        continue;
                    };
                    let model_info = self.construct_model_info(model, selected, config).await;
                    // Descriptor construction may await local policy I/O. On a scope
                    // change, recapture current memory without repeating the refresh.
                    if self.cache_manager.identity_is_current(&identity) {
                        return ModelCatalogSelection {
                            model_info,
                            available_models,
                            refresh_error,
                        };
                    }
                }
            }
            .instrument(tracing::info_span!(
                "get_model_info_and_available_models",
                model = model,
                refresh_strategy = %refresh_strategy
            )),
        )
    }

    fn raw_model_catalog(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<ModelsResponse>> {
        Box::pin(async move {
            self.note_catalog_activity(refresh_strategy).await;
            OpenAiModelsManager::raw_model_catalog(self, refresh_strategy, http_client_factory)
                .await
        })
    }

    fn get_remote_models(&self) -> ModelsManagerFuture<'_, Vec<ModelInfo>> {
        Box::pin(async move {
            self.note_catalog_activity(RefreshStrategy::Offline).await;
            self.ensure_current_cache_identity().await;
            self.state.read().await.remote_models.clone()
        })
    }

    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        self.try_ensure_current_cache_identity()?;
        Ok(self.state.try_read()?.remote_models.clone())
    }

    fn try_list_models_shared(&self) -> Result<Arc<Vec<ModelPreset>>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        self.try_ensure_current_cache_identity()?;
        let uses_codex_backend = self
            .auth_manager()
            .is_some_and(AuthManager::current_auth_uses_codex_backend);
        Ok(self
            .state
            .try_read()?
            .available_models
            .for_auth(uses_codex_backend))
    }

    fn get_model_info<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
    ) -> ModelsManagerFuture<'a, ModelInfo> {
        Box::pin(
            async move {
                self.note_catalog_activity(RefreshStrategy::Offline).await;
                self.ensure_current_cache_identity().await;
                let selected = self.state.read().await.select_model_info(model);
                self.construct_model_info(model, selected, config).await
            }
            .instrument(tracing::info_span!("get_model_info", model = model)),
        )
    }

    fn auth_manager(&self) -> Option<&AuthManager> {
        self.auth_manager.as_deref()
    }

    fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        builtin_collaboration_mode_presets()
    }

    fn notify_etag(
        self: Arc<Self>,
        etag: String,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'static, ()> {
        Arc::clone(&self).submit_etag_notice(etag, http_client_factory);
        Box::pin(async move { self.wait_for_etag_refresh().await })
    }
}

impl OpenAiModelsManager {
    async fn raw_model_catalog(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<ModelsResponse> {
        self.refresh_available_models(refresh_strategy, &http_client_factory)
            .await?;
        Ok(ModelsResponse {
            models: self.get_remote_models().await,
        })
    }

    /// Seed provider-owned discovery before sharing this manager with consumers.
    pub fn with_discovered_catalog(mut self, models: Vec<ModelInfo>, remaining: Duration) -> Self {
        if self.endpoint_client.has_authoritative_catalog() {
            let normalized = normalize_model_catalog_with_rejections(models);
            let state = self.state.get_mut();
            state.replace_catalog(normalized);
            state.fresh_until = Some(Instant::now() + remaining.min(self.cache_manager.ttl()));
        }
        self
    }

    fn submit_etag_notice(self: Arc<Self>, etag: String, http_client_factory: HttpClientFactory) {
        let should_start_worker = {
            let mut state = self
                .etag_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Deduplicate against the latest notice, not a superseded in-flight
            // request. With A in flight and B pending, another A supersedes B.
            let latest_etag = state
                .pending
                .as_ref()
                .map(|pending| pending.etag.as_str())
                .or(state.active_etag.as_deref());
            if latest_etag == Some(etag.as_str()) {
                return;
            }
            state.generation = state.generation.saturating_add(1);
            state.pending = Some(EtagRefreshNotice {
                generation: state.generation,
                etag,
                http_client_factory,
            });
            if state.worker_running {
                false
            } else {
                state.worker_running = true;
                true
            }
        };
        if should_start_worker {
            let exit_guard = EtagRefreshWorkerExitGuard::new(Arc::clone(&self));
            tokio::spawn(async move { self.run_etag_refresh_worker(exit_guard).await });
        }
    }

    async fn wait_for_etag_refresh(&self) {
        loop {
            let idle = self.etag_refresh_idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();

            let worker_running = self
                .etag_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .worker_running;
            if !worker_running {
                return;
            }

            idle.await;
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes model catalog and cache refresh transactions across network and disk awaits"
    )]
    async fn run_etag_refresh_worker(self: Arc<Self>, mut exit_guard: EtagRefreshWorkerExitGuard) {
        loop {
            let notice = {
                let mut state = self
                    .etag_refresh
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let notice = state.pending.take();
                if let Some(notice) = &notice {
                    state.active_etag = Some(notice.etag.clone());
                } else {
                    state.active_etag = None;
                    state.worker_running = false;
                    exit_guard.disarm();
                }
                notice
            };
            let Some(notice) = notice else {
                self.etag_refresh_idle.notify_waiters();
                return;
            };

            let _refresh = self.refresh_gate.lock().await;
            let refresh_identity = self.ensure_current_cache_identity().await;
            let current_etag = self.get_etag().await;
            let cooling_down = self.etag_refresh.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .failed_hint.as_ref().is_some_and(|(identity, etag, retry_at)| {
                    identity == &refresh_identity && etag == &notice.etag && Instant::now() < *retry_at
                });
            if cooling_down {
                // Drop this hint, not the worker or any newer pending hint.
                // Explicit refreshes retain their existing independent policy.
                continue;
            }
            // Inference hints carry no frozen request authority. Equal opaque
            // validators cannot confirm current-scope freshness after an auth switch.
            if current_etag.as_deref() == Some(notice.etag.as_str()) {
                // Keep the existing expiry; only scoped /models responses renew it.
            } else {
                let write_basis = match self
                    .cache_manager
                    .write_basis_for_identity(&refresh_identity)
                    .await
                {
                    Ok(basis) => Some(basis),
                    Err(err) => {
                        error!("failed to capture models cache revision before refresh: {err}");
                        None
                    }
                };
                match self
                    .fetch_models(
                        &notice.http_client_factory,
                        current_etag.as_deref(),
                        &refresh_identity,
                    )
                    .await
                {
                    Ok(ModelsFetchResult::Modified { models, etag }) => {
                        if !self.cache_manager.identity_is_current(&refresh_identity) {
                            self.ensure_current_cache_identity().await;
                            continue;
                        }
                        let merged_models = self.merged_remote_models(models.clone()).await;
                        let (should_apply, identity_is_current) = {
                            let mut model_state = self.state.write().await;
                            let refresh_state = self
                                .etag_refresh
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let identity_is_current = model_state.active_cache_identity
                                == refresh_identity
                                && self.cache_manager.identity_is_current(&refresh_identity);
                            if refresh_state.generation == notice.generation && identity_is_current
                            {
                                model_state.replace_catalog(merged_models);
                                model_state.etag = etag.clone();
                                model_state.fresh_until =
                                    Some(Instant::now() + self.cache_manager.ttl());
                                (true, true)
                            } else {
                                (false, identity_is_current)
                            }
                        };
                        if !identity_is_current {
                            self.ensure_current_cache_identity().await;
                            continue;
                        }
                        if should_apply
                            && let Some(write_basis) = write_basis.as_ref()
                            && self
                                .cache_manager
                                .persist_cache_for_identity_outcome(
                                    &models,
                                    etag,
                                    crate::client_version_to_whole(),
                                    &refresh_identity,
                                    write_basis,
                                )
                                .await
                                == crate::cache::CacheWriteOutcome::RevisionConflict
                        {
                            self.mark_memory_unconfirmed().await;
                        }
                    }
                    Ok(ModelsFetchResult::NotModified) => {
                        let (should_renew, identity_is_current) = {
                            let mut model_state = self.state.write().await;
                            let refresh_state = self
                                .etag_refresh
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let identity_is_current = model_state.active_cache_identity
                                == refresh_identity
                                && self.cache_manager.identity_is_current(&refresh_identity);
                            // An identity reset can discard the snapshot while
                            // the conditional request is in flight.
                            let should_renew = current_etag.is_some()
                                && model_state.etag == current_etag
                                && refresh_state.generation == notice.generation
                                && identity_is_current;
                            if should_renew {
                                model_state.fresh_until =
                                    Some(Instant::now() + self.cache_manager.ttl());
                            }
                            (should_renew, identity_is_current)
                        };
                        if !identity_is_current {
                            self.ensure_current_cache_identity().await;
                            continue;
                        }
                        if should_renew
                            && let (Some(etag), Some(write_basis)) =
                                (current_etag, write_basis.as_ref())
                            && let Err(err) = self
                                .cache_manager
                                .renew_cache_ttl_for_identity_if_unchanged(
                                    &crate::client_version_to_whole(),
                                    &etag,
                                    &refresh_identity,
                                    write_basis,
                                )
                                .await
                        {
                            error!("failed to renew cache TTL after conditional refresh: {err}");
                            if err.kind() == std::io::ErrorKind::InvalidData {
                                self.mark_memory_unconfirmed().await;
                            }
                        }
                    }
                    Err(err) => {
                        self.etag_refresh.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .failed_hint = Some((refresh_identity, notice.etag,
                                Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN));
                        error!("failed to refresh available models: {err}");
                    }
                }
            }

            let mut state = self
                .etag_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.active_etag = None;
        }
    }

    async fn construct_model_info(
        &self,
        model: &str,
        selected: Result<Option<ModelInfo>, ()>,
        config: &ModelsManagerConfig,
    ) -> ModelInfo {
        let mut info = construct_model_info_from_selected(model, selected, config).await;
        if self.endpoint_client.has_authoritative_catalog() && info.used_fallback_model_metadata {
            // Discovery membership does not establish image support for
            // an explicitly selected model missing from the snapshot.
            info.input_modalities = vec![codex_protocol::openai_models::InputModality::Text];
        }
        info
    }

    /// Refresh available models according to the specified strategy.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Offline cache loads join the refresh transaction only when the gate is free"
    )]
    async fn refresh_available_models(
        &self,
        refresh_strategy: RefreshStrategy,
        http_client_factory: &HttpClientFactory,
    ) -> CoreResult<()> {
        self.ensure_current_cache_identity().await;
        if refresh_strategy != RefreshStrategy::Online && self.memory_is_fresh().await {
            return Ok(());
        }
        let mut probed_cache_identity = None;
        if refresh_strategy == RefreshStrategy::OnlineIfUncached
            && !self.endpoint_client.has_authoritative_catalog()
            && !self.endpoint_client.has_command_auth()
        {
            // A fresh disk snapshot needs no request authentication. Probe only
            // when the transaction is free: an ineligible consumer must never
            // queue behind a network refresh. Release before resolving auth on a miss.
            if let Ok(_refresh) = self.refresh_gate.try_lock() {
                let identity = self.ensure_current_cache_identity().await;
                let result = self.try_load_cache_locked_for_identity(&identity).await;
                if !matches!(&result,
                    Err(codex_protocol::error::CodexErr::Io(error))
                        if error.kind() == std::io::ErrorKind::WouldBlock)
                {
                    probed_cache_identity = Some(identity);
                }
                match result {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(err) => error!("models cache unavailable before auth eligibility: {err}"),
                }
            }
        }
        if refresh_strategy == RefreshStrategy::Offline || !self.should_refresh_models().await {
            if refresh_strategy != RefreshStrategy::Online {
                // Offline snapshot readers must not wait behind a network transaction.
                // A completed miss/error is a request-local snapshot, not a
                // persistent negative cache. Probe again only for a new scope
                // or when the refresh/file-lock gate could not run.
                let identity = self.ensure_current_cache_identity().await;
                if probed_cache_identity.as_deref() != Some(identity.as_str())
                    && let Ok(_refresh) = self.refresh_gate.try_lock()
                    && let Err(err) = self.try_load_cache_locked().await
                {
                    error!("models cache unavailable; retaining eligible memory catalog: {err}");
                }
            }
            return Ok(());
        }
        self.fetch_and_update_models(
            http_client_factory,
            refresh_strategy == RefreshStrategy::OnlineIfUncached,
        )
        .await
    }

    async fn mark_memory_unconfirmed(&self) {
        let mut state = self.state.write().await;
        state.fresh_until = None;
        state.etag = None;
    }

    async fn memory_is_fresh(&self) -> bool {
        let state = self.state.read().await;
        self.cache_manager
            .identity_is_current(&state.active_cache_identity)
            && state
                .fresh_until
                .is_some_and(|deadline| Instant::now() < deadline)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Eligible disk loads join the refresh transaction only when the gate is free"
    )]
    async fn note_catalog_activity(&self, strategy: RefreshStrategy) {
        self.ensure_current_cache_identity().await;
        if strategy == RefreshStrategy::Offline {
            // Metadata-only readers use the current identity's snapshot or the
            // bundled/minimal fallback, not a network freshness guarantee. Do
            // not join the background worker's network/persistence lifetime.
            self.model_catalog_activity.note_activity_without_waiting();
            return;
        }
        // A periodic refresh must not hold up a consumer that can already use
        // an unexpired snapshot for the current account/provider. Identity
        // changes reset freshness before this check; explicit online requests
        // and cold/expired caches still join the first-refresh gate.
        if strategy != RefreshStrategy::Online
            && self.model_catalog_activity.initial_refresh_wait_is_due()
            && !self.memory_is_fresh().await
        {
            // Cold readers should evaluate an eligible disk snapshot before
            // joining the initial network refresh. Never queue behind a refresh
            // transaction. Without an active gate there is nothing to bypass:
            // read-only metadata lookups must remain free of disk I/O and
            // exclusive state publication, even when memory is not fresh.
            if let Ok(_refresh) = self.refresh_gate.try_lock()
                && let Err(err) = self.try_load_cache_locked().await
            {
                error!("models cache unavailable before initial refresh: {err}");
            }
        }
        if strategy != RefreshStrategy::Online && self.memory_is_fresh().await {
            self.model_catalog_activity.note_activity_without_waiting();
        } else {
            self.model_catalog_activity.note_activity().await;
        }
    }

    async fn mark_memory_fresh(&self, identity: &str, remaining: Duration) {
        let mut state = self.state.write().await;
        if state.active_cache_identity == identity
            && self.cache_manager.identity_is_current(identity)
        {
            state.fresh_until = Some(Instant::now() + remaining);
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes model catalog and cache refresh transactions across network and disk awaits"
    )]
    async fn fetch_and_update_models(
        &self,
        http_client_factory: &HttpClientFactory,
        use_cache: bool,
    ) -> CoreResult<()> {
        let mut refresh = self.refresh_gate.lock().await;
        if use_cache {
            if self.memory_is_fresh().await {
                return Ok(());
            }
            match self.try_load_cache_locked().await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(err) => error!("models cache unavailable; fetching remote models: {err}"),
            }
        }
        let fetch_identity = self.ensure_current_cache_identity().await;
        if use_cache
            && let Some(failure) = refresh.as_ref()
            && failure.identity == fetch_identity
            && Instant::now() < failure.retry_at
        {
            // Catalog consumers surface an error, not a successful stale result.
            // Keep the original error as the shared I/O error's source.
            return Err(std::io::Error::other(Arc::clone(&failure.error)).into());
        }
        let client_version = crate::client_version_to_whole();
        let current_etag = self.get_etag().await;
        let write_basis = match self
            .cache_manager
            .write_basis_for_identity(&fetch_identity)
            .await
        {
            Ok(basis) => Some(basis),
            Err(err) => {
                error!("failed to capture models cache revision before fetch: {err}");
                None
            }
        };
        let result = match self
            .fetch_models(
                http_client_factory,
                current_etag.as_deref(),
                &fetch_identity,
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                let error = Arc::new(error);
                *refresh = Some(ModelsRefreshFailure {
                    identity: fetch_identity,
                    retry_at: Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN,
                    error: Arc::clone(&error),
                });
                return Err(std::io::Error::other(error).into());
            }
        };
        *refresh = None;
        match result {
            ModelsFetchResult::Modified { models, etag } => {
                if !self.cache_manager.identity_is_current(&fetch_identity) {
                    self.ensure_current_cache_identity().await;
                    return Ok(());
                }
                if !self
                    .apply_remote_models_and_etag_for_identity(
                        models.clone(),
                        etag.clone(),
                        &fetch_identity,
                        /*fresh_until*/ None,
                    )
                    .await
                {
                    self.ensure_current_cache_identity().await;
                    return Ok(());
                }
                self.mark_memory_fresh(&fetch_identity, self.cache_manager.ttl())
                    .await;
                if let Some(write_basis) = write_basis
                    && self
                        .cache_manager
                        .persist_cache_for_identity_outcome(
                            &models,
                            etag,
                            client_version,
                            &fetch_identity,
                            &write_basis,
                        )
                        .await
                        == crate::cache::CacheWriteOutcome::RevisionConflict
                {
                    self.mark_memory_unconfirmed().await;
                }
            }
            ModelsFetchResult::NotModified => {
                if !self.cache_manager.identity_is_current(&fetch_identity) {
                    self.ensure_current_cache_identity().await;
                    return Ok(());
                }
                if current_etag.is_some() {
                    self.mark_memory_fresh(&fetch_identity, self.cache_manager.ttl())
                        .await;
                }
                if let (Some(etag), Some(write_basis)) = (current_etag, write_basis.as_ref())
                    && let Err(err) = self
                        .cache_manager
                        .renew_cache_ttl_for_identity_if_unchanged(
                            &client_version,
                            &etag,
                            &fetch_identity,
                            write_basis,
                        )
                        .await
                {
                    error!("failed to renew cache TTL after conditional refresh: {err}");
                    if err.kind() == std::io::ErrorKind::InvalidData {
                        self.mark_memory_unconfirmed().await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn fetch_models(
        &self,
        http_client_factory: &HttpClientFactory,
        etag: Option<&str>,
        expected_identity: &str,
    ) -> CoreResult<ModelsFetchResult> {
        let result = self
            .endpoint_client
            .list_models_for_identity(
                &crate::client_version_to_whole(),
                http_client_factory.clone(),
                etag,
                expected_identity,
            )
            .await?;
        if let ModelsFetchResult::Modified { models, .. } = &result {
            validate_catalog_capabilities(models).map_err(CodexErr::InvalidRequest)?;
        }
        Ok(result)
    }

    async fn should_refresh_models(&self) -> bool {
        self.endpoint_client.has_authoritative_catalog()
            || self.endpoint_client.has_command_auth()
            || self.endpoint_client.uses_codex_backend().await
    }

    async fn get_etag(&self) -> Option<String> {
        self.state.read().await.etag.clone()
    }

    /// Reset identity-scoped in-memory state when the authoritative auth scope changes.
    async fn ensure_current_cache_identity(&self) -> String {
        {
            let state = self.state.read().await;
            let current_identity = self.cache_manager.current_identity();
            if state.active_cache_identity == current_identity {
                return current_identity;
            }
        }
        let mut state = self.state.write().await;
        let current_identity = self.cache_manager.current_identity();
        if state.reset_for_cache_identity(current_identity.clone(), || {
            self.endpoint_client.has_authoritative_catalog()
        }) {
            info!(
                mismatch_category = "provider_cache_identity",
                "models cache: reset identity-scoped in-memory catalog"
            );
        }
        current_identity
    }

    /// Reset identity-scoped state for synchronous callers without waiting for the state lock.
    fn try_ensure_current_cache_identity(&self) -> Result<(), TryLockError> {
        let current_identity = self.cache_manager.current_identity();
        {
            let state = self.state.try_read()?;
            if state.active_cache_identity == current_identity {
                return Ok(());
            }
        }

        let mut state = self.state.try_write()?;
        if state.reset_for_cache_identity(self.cache_manager.current_identity(), || {
            self.endpoint_client.has_authoritative_catalog()
        }) {
            info!(
                mismatch_category = "provider_cache_identity",
                "models cache: reset identity-scoped in-memory catalog"
            );
        }
        Ok(())
    }

    /// Replace the identity-scoped catalog and validator from an accepted fetch or cache entry.
    async fn apply_remote_models_and_etag_for_identity(
        &self,
        models: Vec<ModelInfo>,
        etag: Option<String>,
        expected_identity: &str,
        fresh_until: Option<Instant>,
    ) -> bool {
        let merged_models = self.merged_remote_models(models).await;
        let mut state = self.state.write().await;
        if state.active_cache_identity != expected_identity
            || !self.cache_manager.identity_is_current(expected_identity)
        {
            return false;
        }
        state.replace_catalog(merged_models);
        state.etag = etag;
        state.fresh_until = fresh_until;
        true
    }

    async fn merged_remote_models(&self, models: Vec<ModelInfo>) -> NormalizedModelCatalog {
        let normalized = normalize_model_catalog_with_rejections(models);
        if self.endpoint_client.has_authoritative_catalog() {
            return normalized;
        }
        let rejected_slugs = normalized.rejected_slugs;
        let mut models = normalized.models;
        if !models.is_empty() {
            // Local policy reads the live default file. Keep the refresh transaction
            // on the caller and pass only model data to the blocking worker.
            let span = tracing::Span::current();
            models = tokio::task::spawn_blocking(move || {
                span.in_scope(|| crate::prompt_resolver::apply_prompt_policy(&mut models));
                models
            })
            .await
            .unwrap_or_else(|error| {
                if error.is_panic() {
                    std::panic::resume_unwind(error.into_panic());
                }
                panic!("model catalog policy worker stopped before producing a catalog: {error}");
            });
        }
        // Use the remote models list as the source of truth if it contains at least one
        // non-hidden model and the user is using ChatGPT auth.
        let should_use_remote_models_only = !models.is_empty()
            && models
                .iter()
                .any(|model| model.visibility == ModelVisibility::List)
            && self.auth_manager.as_ref().is_some_and(|auth_manager| {
                auth_manager
                    .auth_mode()
                    .is_some_and(AuthMode::has_chatgpt_account)
            });
        if should_use_remote_models_only {
            NormalizedModelCatalog {
                models,
                rejected_slugs,
            }
        } else {
            let mut existing_models = load_bundled_models_or_panic();
            existing_models.retain(|model| !rejected_slugs.contains(&model.slug));
            let mut existing_indices: HashMap<String, usize> = existing_models
                .iter()
                .enumerate()
                .map(|(index, model)| (model.slug.clone(), index))
                .collect();
            for model in models {
                if let Some(&existing_index) = existing_indices.get(&model.slug) {
                    existing_models[existing_index] = model;
                } else {
                    existing_indices.insert(model.slug.clone(), existing_models.len());
                    existing_models.push(model);
                }
            }
            // The merged catalog is the active catalog too: keep it slug-ordered
            // with bundled definitions validated, as every other branch is.
            let mut merged = normalize_model_catalog_with_rejections(existing_models);
            merged.rejected_slugs.extend(rejected_slugs);
            merged
        }
    }


    async fn try_load_cache_locked(&self) -> CoreResult<bool> {
        let load_identity = self.ensure_current_cache_identity().await;
        self.try_load_cache_locked_for_identity(&load_identity).await
    }

    async fn try_load_cache_locked_for_identity(&self, load_identity: &str) -> CoreResult<bool> {
        if self.memory_is_fresh().await {
            return Ok(true);
        }
        let _timer =
            codex_otel::start_global_timer("codex.remote_models.load_cache.duration_ms", &[]);
        let client_version = crate::client_version_to_whole();
        info!(client_version, "models cache: evaluating cache eligibility");
        let cache = match self
            .cache_manager
            .load_fresh_for_identity(&client_version, load_identity)
            .await?
        {
            Some(cache) => cache,
            None => {
                info!("models cache: no usable cache entry");
                return Ok(false);
            }
        };
        if !self.cache_manager.identity_is_current(load_identity) {
            self.ensure_current_cache_identity().await;
            return Ok(false);
        }
        // Carry the disk entry's deadline across policy preparation and the
        // publication lock. Time spent there must not extend its freshness.
        let now = Instant::now();
        let Ok(age) = (chrono::Utc::now() - cache.fetched_at).to_std() else {
            info!("models cache: cache timestamp is in the future");
            return Ok(false);
        };
        let fresh_until = now + self.cache_manager.ttl().saturating_sub(age);
        let models_count = cache.models.len();
        if !self
            .apply_remote_models_and_etag_for_identity(
                cache.models,
                cache.etag.clone(),
                load_identity,
                Some(fresh_until),
            )
            .await
        {
            self.ensure_current_cache_identity().await;
            return Ok(false);
        }
        if !self.cache_manager.identity_is_current(load_identity) {
            self.ensure_current_cache_identity().await;
            return Ok(false);
        }
        info!(
            models_count,
            etag = ?cache.etag,
            "models cache: cache entry applied"
        );
        // Keep the snapshot available to non-waiting readers even if it aged
        // out during preparation; online-if-uncached callers must still refresh.
        Ok(Instant::now() < fresh_until)
    }
}

impl ModelsManager for StaticModelsManager {
    fn model_catalog_activity(&self) -> Arc<ModelCatalogActivity> {
        Arc::clone(&self.model_catalog_activity)
    }

    fn refresh_models_for_background(
        &self,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn list_models(
        &self,
        _refresh_strategy: RefreshStrategy,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Vec<ModelPreset>>> {
        Box::pin(async move {
            self.model_catalog_activity.note_activity().await;
            let uses_codex_backend = self
                .auth_manager()
                .is_some_and(AuthManager::current_auth_uses_codex_backend);
            Ok(self
                .available_models
                .for_auth(uses_codex_backend)
                .as_ref()
                .clone())
        })
    }

    fn list_models_shared(
        &self,
        _refresh_strategy: RefreshStrategy,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<Arc<Vec<ModelPreset>>>> {
        Box::pin(async move {
            self.model_catalog_activity.note_activity().await;
            let uses_codex_backend = self
                .auth_manager()
                .is_some_and(AuthManager::current_auth_uses_codex_backend);
            Ok(self.available_models.for_auth(uses_codex_backend))
        })
    }

    fn get_model_info_and_available_models<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
        _refresh_strategy: RefreshStrategy,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'a, ModelCatalogSelection> {
        Box::pin(
            async move {
                let model_info = self.get_model_info(model, config).await;
                let uses_codex_backend = self
                    .auth_manager()
                    .is_some_and(AuthManager::current_auth_uses_codex_backend);
                ModelCatalogSelection {
                    model_info,
                    available_models: self.available_models.for_auth(uses_codex_backend),
                    refresh_error: None,
                }
            }
            .instrument(tracing::info_span!(
                "get_model_info_and_available_models",
                model = model
            )),
        )
    }

    fn get_default_model<'a>(
        &'a self,
        model: &'a Option<String>,
        allow_provider_model_fallback: bool,
        refresh_strategy: RefreshStrategy,
        http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'a, CoreResult<String>> {
        Box::pin(
            async move {
                if self.explicit_selection_required {
                    return model.clone().ok_or_else(|| CodexErr::Fatal(
                        "Provider model availability is not established for the current endpoint/region; set an explicit model or model_catalog_json after checking provider availability.".into(),
                    ));
                }
                if !allow_provider_model_fallback && let Some(model) = model.as_ref() {
                    return Ok(model.clone());
                }
                let available_models = self
                    .list_models_shared(refresh_strategy, http_client_factory)
                    .await?;
                let requested_model = model.as_deref();

                if allow_provider_model_fallback {
                    if requested_model_is_available(requested_model, &available_models)
                        && let Some(requested_model) = requested_model
                    {
                        return Ok(requested_model.to_string());
                    }
                    return default_model_from_available(available_models.as_slice());
                }

                default_model_from_available(available_models.as_slice())
            }
            .instrument(tracing::info_span!(
                "get_default_model",
                model.provided = model.is_some(),
                allow_provider_model_fallback,
                refresh_strategy = %refresh_strategy
            )),
        )
    }

    fn raw_model_catalog(
        &self,
        _refresh_strategy: RefreshStrategy,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'_, CoreResult<ModelsResponse>> {
        Box::pin(async move {
            self.model_catalog_activity.note_activity().await;
            Ok(ModelsResponse {
                models: self.get_remote_models().await,
            })
        })
    }

    fn get_remote_models(&self) -> ModelsManagerFuture<'_, Vec<ModelInfo>> {
        Box::pin(async {
            self.model_catalog_activity.note_activity().await;
            self.remote_models.clone()
        })
    }

    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        Ok(self.remote_models.clone())
    }

    fn try_list_models_shared(&self) -> Result<Arc<Vec<ModelPreset>>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        let uses_codex_backend = self
            .auth_manager()
            .is_some_and(AuthManager::current_auth_uses_codex_backend);
        Ok(self.available_models.for_auth(uses_codex_backend))
    }

    fn get_model_info<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
    ) -> ModelsManagerFuture<'a, ModelInfo> {
        Box::pin(
            async move {
                self.model_catalog_activity.note_activity().await;
                let selected =
                    select_model_info_with_rejections(model, &self.remote_models, &self.rejected_slugs)
                        .map(|info| info.cloned());
                construct_model_info_from_selected(model, selected, config).await
            }
            .instrument(tracing::info_span!("get_model_info", model = model)),
        )
    }

    fn auth_manager(&self) -> Option<&AuthManager> {
        self.auth_manager.as_deref()
    }

    fn list_collaboration_modes(&self) -> Vec<CollaborationModeMask> {
        builtin_collaboration_mode_presets()
    }

    fn notify_etag(
        self: Arc<Self>,
        _etag: String,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsManagerFuture<'static, ()> {
        Box::pin(async {})
    }
}

/// Quarantine every conflicting slug, rather than letting input order choose
/// metadata. Apply before auth-dependent merging, including cache loads.
fn normalize_model_catalog(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    normalize_model_catalog_with_rejections(models).models
}

/// A genuinely empty catalog is meaningful, but a nonempty catalog whose rows
/// all fail capability validation must not replace the last good snapshot.
/// Raw rows are retained on disk so quarantine can be rebuilt on cache load.
pub(crate) fn validate_catalog_capabilities(models: &[ModelInfo]) -> Result<(), String> {
    let Some((first, rest)) = models.split_first() else {
        return Ok(());
    };
    match first.validate_capabilities() {
        Err(error) if !rest.iter().any(|model| model.validate_capabilities().is_ok()) => Err(error),
        _ => Ok(()),
    }
}

struct NormalizedModelCatalog {
    models: Vec<ModelInfo>,
    rejected_slugs: std::collections::BTreeSet<String>,
}

fn normalize_model_catalog_with_rejections(models: Vec<ModelInfo>) -> NormalizedModelCatalog {
    let mut by_slug = std::collections::BTreeMap::<String, Option<ModelInfo>>::new();
    for model in models {
        if let Err(error) = model.validate_capabilities() {
            tracing::warn!(%error, "quarantining invalid model capabilities");
            by_slug.insert(model.slug.clone(), None);
            continue;
        }
        match by_slug.entry(model.slug.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(model));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry
                    .get()
                    .as_ref()
                    .is_some_and(|existing| existing != &model)
                {
                    entry.insert(None);
                }
            }
        }
    }
    let mut normalized = NormalizedModelCatalog {
        models: Vec::new(),
        rejected_slugs: std::collections::BTreeSet::new(),
    };
    for (slug, model) in by_slug {
        if let Some(model) = model {
            normalized.models.push(model);
        } else {
            tracing::warn!(%slug, "quarantining rejected model definitions");
            normalized.rejected_slugs.insert(slug);
        }
    }
    normalized
}

fn select_model_info_with_rejections<'a>(
    model: &str,
    candidates: &'a [ModelInfo],
    rejected_slugs: &std::collections::BTreeSet<String>,
) -> Result<Option<&'a ModelInfo>, ()> {
    // Resolve in normal lookup order. A rejected slug blocks a less
    // specific match, not an exact or longer surviving model slug.
    let lookup = |slug| {
        let candidate = find_normalized_model_by_longest_prefix(slug, candidates);
        if rejected_slugs.iter().any(|rejected| {
            candidate.is_none_or(|candidate| rejected.len() >= candidate.slug.len())
                && model_info::matches_model_slug(slug, rejected)
        }) {
            Err(())
        } else {
            Ok(candidate)
        }
    };
    lookup(model).and_then(|remote| {
        if remote.is_some() {
            return Ok(remote);
        }
        model_info::namespaced_model_suffix(model).map_or(Ok(None), lookup)
    })
}

fn load_bundled_models() -> Result<Vec<ModelInfo>, std::io::Error> {
    Ok(crate::bundled_models()?.models.clone())
}

fn load_bundled_models_or_panic() -> Vec<ModelInfo> {
    require_bundled_models(load_bundled_models())
}

fn require_bundled_models(result: Result<Vec<ModelInfo>, std::io::Error>) -> Vec<ModelInfo> {
    result.unwrap_or_else(|err| panic!("bundled model catalog must load: {err}"))
}

fn default_model_from_available(available: impl AsRef<[ModelPreset]>) -> CoreResult<String> {
    let available = available.as_ref();
    available
        .iter()
        .find(|model| model.is_default)
        .or_else(|| available.first())
        .map(|model| model.model.clone())
        .ok_or_else(|| CodexErr::Fatal("model catalog does not contain a usable model".to_string()))
}

fn requested_model_is_available(
    requested_model: Option<&str>,
    available_models: &[ModelPreset],
) -> bool {
    requested_model.is_some_and(|requested_model| {
        available_models
            .iter()
            .any(|available_model| available_model.model == requested_model)
    })
}


fn find_normalized_model_by_longest_prefix<'a>(
    model: &str,
    candidates: &'a [ModelInfo],
) -> Option<&'a ModelInfo> {
    candidates
        .iter()
        .filter(|candidate| model_info::matches_model_slug(model, &candidate.slug))
        .max_by_key(|candidate| candidate.slug.len())
}

pub(crate) async fn construct_model_info_from_candidates(
    model: &str,
    candidates: &[ModelInfo],
    config: &ModelsManagerConfig,
) -> ModelInfo {
    let normalized = normalize_model_catalog_with_rejections(candidates.to_vec());
    let selected =
        select_model_info_with_rejections(model, &normalized.models, &normalized.rejected_slugs)
            .map(|info| info.cloned());
    construct_model_info_from_selected(model, selected, config).await
}

async fn construct_model_info_from_selected(
    model: &str,
    remote: Result<Option<ModelInfo>, ()>,
    config: &ModelsManagerConfig,
) -> ModelInfo {
    let remote = remote.unwrap_or_else(|()| {
        tracing::warn!(%model, "using explicit fallback for quarantined model metadata");
        None
    });
    // Fallback and default-backed descriptors may read an explicit policy file
    // override. The worker receives only the selected model, not the catalog guard.
    let mut info = match remote {
        Some(mut remote) if !remote.uses_default_base_instructions => {
            remote.slug = model.to_string();
            remote
        }
        remote => {
            let model = model.to_string();
            tokio::task::spawn_blocking(move || {
                if let Some(mut info) = remote {
                    info.slug = model;
                    info.base_instructions = codex_protocol::models::default_base_instructions();
                    info
                } else {
                    // Fallback builds the base and any mirrored personality
                    // template from one live snapshot. A second refresh here
                    // could leave an older template overriding the new base.
                    model_info::model_info_from_slug(&model)
                }
            })
            .await
            .unwrap_or_else(|error| {
                if error.is_panic() {
                    std::panic::resume_unwind(error.into_panic());
                }
                panic!("model metadata worker stopped before producing a descriptor: {error}");
            })
        }
    };
    model_info::apply_local_personality_messages(&mut info, model);
    model_info::with_config_overrides(info, config)
}

