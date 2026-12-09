use super::cache::ModelsCacheManager;
use super::cache::ModelsCacheSnapshot;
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
// Sequential Offline readers share a short negative observation, never a
// write basis. Cross-process replacement is read on the first call after it.
const OFFLINE_CACHE_MISS_TTL: Duration = Duration::from_millis(250);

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

    /// Submit an inference hint without joining the coalescing worker's lifetime.
    fn hint_etag(self: Arc<Self>, etag: String, http_client_factory: HttpClientFactory) {
        drop(tokio::spawn(self.notify_etag(etag, http_client_factory)));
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
    finalize_available_models(remote_models.iter().map(|model| {
        (ModelPreset::from(model), !model.used_fallback_model_metadata)
    }).collect())
}

fn finalize_available_models(mut presets: Vec<(ModelPreset, bool)>) -> Vec<ModelPreset> {
    // A public ID listing is still useful for explicit selection, but neither
    // membership nor fallback metadata is proof of automatic-selection eligibility.
    let default = presets
        .iter()
        .position(|(preset, known)| *known && preset.show_in_picker)
        .or_else(|| presets.iter().position(|(_, known)| *known));
    presets.iter_mut().enumerate().for_each(|(index, (preset, _))| {
        preset.is_default = default == Some(index);
    });
    presets.into_iter().map(|(preset, _)| preset).collect()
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
            let preset = (ModelPreset::from(model), !model.used_fallback_model_metadata);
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
    refresh_gate: tokio::sync::Mutex<ModelsRefreshState>,
    cache_manager: ModelsCacheManager,
    endpoint_client: SharedModelsEndpointClient,
    auth_manager: Option<Arc<AuthManager>>,
    // If both locks are needed, acquire `state` before `etag_refresh`. Never hold
    // `etag_refresh` across an await point.
    etag_refresh: Mutex<EtagRefreshState>,
    etag_refresh_idle: Notify,
    etag_refresh_changed: Notify,
    model_catalog_activity: Arc<ModelCatalogActivity>,
}

#[derive(Debug, Default)]
struct ModelsRefreshState {
    // Invalidate a disk observation carried across the auth eligibility check
    // if another refresh could have written the cache in the meantime.
    request_generation: u64,
    failure: Option<ModelsRefreshFailure>,
    offline_cache_miss: Option<(CatalogScope, Instant)>,
}

struct DiskCacheObservation {
    scope: CatalogScope,
    request_generation: u64,
    snapshot: Option<ModelsCacheSnapshot>,
}

#[derive(Debug)]
struct ModelsRefreshFailure {
    scope: CatalogScope,
    request_etag: Option<String>,
    notice_etag: Option<String>,
    cache_file_was_missing: bool,
    http_client_factory: HttpClientFactory,
    retry_at: Instant,
    error: Option<CodexErr>,
}

impl ModelsRefreshFailure {
    fn matches(
        &self,
        scope: &CatalogScope,
        request_etag: Option<&str>,
        notice_etag: Option<&str>,
        http_client_factory: &HttpClientFactory,
    ) -> bool {
        &self.scope == scope
            && self.request_etag.as_deref() == request_etag
            && &self.http_client_factory == http_client_factory
            && Instant::now() < self.retry_at
            && (notice_etag.is_none()
                || self.notice_etag.is_none()
                || self.notice_etag.as_deref() == notice_etag)
    }
}

// The built-in discovery adapters expose typed validation, auth, and
// transport failures. Rebuild those variants for cooldown callers; always
// return the original error to the caller that performed the request. An
// external endpoint with an unreplayable error does not get a fabricated I/O
// result: an ordinary caller must ask that endpoint for its actual result.
fn replay_discovery_error(error: &CodexErr) -> Option<CodexErr> {
    use codex_protocol::error::ConnectionFailedError;
    use codex_protocol::error::EnvVarError;
    use codex_protocol::error::ResponseStreamFailed;
    use codex_protocol::error::RetryLimitReachedError;
    use codex_protocol::error::UnexpectedResponseError;
    use codex_protocol::error::UsageLimitReachedError;
    let copy_status = |error: &UnexpectedResponseError| UnexpectedResponseError {
        retry_after: error.retry_after,
        status: error.status,
        body: error.body.clone(),
        user_message: error.user_message.clone(),
        url: error.url.clone(),
        cf_ray: error.cf_ray.clone(),
        request_id: error.request_id.clone(),
        identity_authorization_error: error.identity_authorization_error.clone(),
        identity_error_code: error.identity_error_code.clone(),
    };
    Some(match error {
        CodexErr::InvalidRequest(message) => CodexErr::InvalidRequest(message.clone()),
        CodexErr::RequestBuild(message) => CodexErr::RequestBuild(message.clone()),
        CodexErr::UnsupportedOperation(message) => CodexErr::UnsupportedOperation(message.clone()),
        CodexErr::PreDispatchRetryExhausted(message) => {
            CodexErr::PreDispatchRetryExhausted(message.clone())
        }
        CodexErr::ProviderFailure { code, message } => CodexErr::ProviderFailure {
            code: code.clone(),
            message: message.clone(),
        },
        CodexErr::Timeout => CodexErr::Timeout,
        CodexErr::RequestTimeout => CodexErr::RequestTimeout,
        CodexErr::TurnAborted => CodexErr::TurnAborted,
        CodexErr::Interrupted => CodexErr::Interrupted,
        CodexErr::InvalidImageRequest() => CodexErr::InvalidImageRequest(),
        CodexErr::ContextWindowExceeded => CodexErr::ContextWindowExceeded,
        CodexErr::QuotaExceeded => CodexErr::QuotaExceeded,
        CodexErr::UsageNotIncluded => CodexErr::UsageNotIncluded,
        CodexErr::Stream(message, retry_after) => CodexErr::Stream(message.clone(), *retry_after),
        CodexErr::CyberPolicy { message } => CodexErr::CyberPolicy {
            message: message.clone(),
        },
        CodexErr::ServerOverloaded { retry_after } => CodexErr::ServerOverloaded {
            retry_after: *retry_after,
        },
        CodexErr::InternalServerError { retry_after } => CodexErr::InternalServerError {
            retry_after: *retry_after,
        },
        CodexErr::UnexpectedStatus(error) => CodexErr::UnexpectedStatus(copy_status(error)),
        CodexErr::RegionRestricted(error) => CodexErr::RegionRestricted(copy_status(error)),
        CodexErr::ConnectionFailed(error) => CodexErr::ConnectionFailed(ConnectionFailedError {
            status: error.status,
            message: error.message.clone(),
        }),
        CodexErr::ResponseStreamFailed(error) => {
            CodexErr::ResponseStreamFailed(ResponseStreamFailed {
                message: error.message.clone(),
                status: error.status,
                request_id: error.request_id.clone(),
                idle_timeout: error.idle_timeout,
                reconnectable_close: error.reconnectable_close,
                close_code: error.close_code,
            })
        }
        CodexErr::RetryLimit(error) => CodexErr::RetryLimit(RetryLimitReachedError {
            retry_after: error.retry_after,
            status: error.status,
            request_id: error.request_id.clone(),
        }),
        CodexErr::UsageLimitReached(error) => CodexErr::UsageLimitReached(UsageLimitReachedError {
            plan_type: error.plan_type.clone(),
            resets_at: error.resets_at,
            rate_limits: error.rate_limits.clone(),
            promo_message: error.promo_message.clone(),
            rate_limit_reached_type: error.rate_limit_reached_type,
        }),
        CodexErr::RefreshTokenFailed(error) => CodexErr::RefreshTokenFailed(error.clone()),
        CodexErr::EnvVar(error) => CodexErr::EnvVar(EnvVarError {
            var: error.var.clone(),
            instructions: error.instructions.clone(),
        }),
        CodexErr::Io(error) => CodexErr::Io(error.raw_os_error().map_or_else(
            || std::io::Error::new(error.kind(), error.to_string()),
            std::io::Error::from_raw_os_error,
        )),
        _ => return None,
    })
}

enum CatalogPersistence {
    Save {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
    Renew {
        etag: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogScope {
    identity: String,
    generation: u64,
}

fn missing_request_validator() -> CodexErr {
    CodexErr::InvalidRequest(
        "model discovery returned Not Modified without a request validator".into(),
    )
}

fn catalog_scope_changed() -> CodexErr {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "model catalog identity changed during refresh",
    )
    .into()
}

#[derive(Debug)]
struct ModelState {
    remote_models: Vec<ModelInfo>,
    rejected_slugs: std::collections::BTreeSet<String>,
    available_models: AvailableModelPresets,
    etag: Option<String>,
    active_cache_identity: String,
    identity_generation: u64,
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
            identity_generation: 0,
            fresh_until: None,
        }
    }

    fn scope(&self) -> CatalogScope {
        CatalogScope {
            identity: self.active_cache_identity.clone(),
            generation: self.identity_generation,
        }
    }

    fn is_in_scope(&self, scope: &CatalogScope) -> bool {
        self.identity_generation == scope.generation && self.active_cache_identity == scope.identity
    }

    fn install_catalog(
        &mut self,
        catalog: NormalizedModelCatalog,
        etag: Option<String>,
        fresh_until: Option<Instant>,
    ) {
        self.replace_catalog(catalog);
        self.etag = etag;
        self.fresh_until = fresh_until;
    }

    fn select_model_info(&self, model: &str, exact_only: bool) -> Result<Option<ModelInfo>, ()> {
        if exact_only {
            if self.rejected_slugs.contains(model) {
                return Err(());
            }
            return Ok(self
                .remote_models
                .binary_search_by(|candidate| candidate.slug.as_str().cmp(model))
                .ok()
                .map(|index| self.remote_models[index].clone()));
        }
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
        self.identity_generation += 1;
        true
    }
}

#[derive(Debug)]
struct EtagRefreshState {
    // Mirrors the installed scope under the state -> etag_refresh lock order.
    // Synchronous hint submission must not wait for the async model-state lock.
    installed_scope: CatalogScope,
    active: Option<EtagRefreshNotice>,
    pending: Option<EtagRefreshNotice>,
    worker_running: bool,
}

#[derive(Clone, Debug)]
struct EtagRefreshNotice {
    scope: CatalogScope,
    etag: String,
    http_client_factory: HttpClientFactory,
    // An equal-current hint must not cancel a different hint that was
    // coalesced before the worker could validate it.
    revalidate_if_equal: bool,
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
        state.active = None;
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
        let state = ModelState::new(remote_models, None, active_cache_identity);
        let etag_refresh = EtagRefreshState {
            installed_scope: state.scope(),
            active: None,
            pending: None,
            worker_running: false,
        };
        Self {
            state: RwLock::new(state),
            refresh_gate: tokio::sync::Mutex::new(ModelsRefreshState::default()),
            cache_manager,
            endpoint_client,
            auth_manager,
            etag_refresh: Mutex::new(etag_refresh),
            etag_refresh_idle: Notify::new(),
            etag_refresh_changed: Notify::new(),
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
        crate::prompt_resolver::apply_prompt_policy_to_promptless_models(&mut remote_models);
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
                .map(|_| ())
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
            let refreshed = self
                .refresh_available_models(refresh_strategy, &http_client_factory)
                .await?;
            let (scope, models) = self
                .current_snapshot(|state| {
                    (
                        state.scope(),
                        state.available_models.for_auth(self.uses_codex_catalog()),
                    )
                })
                .await;
            if refresh_strategy != RefreshStrategy::Offline && scope != refreshed {
                return Err(catalog_scope_changed());
            }
            Ok(models)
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
                let refreshed = self
                    .refresh_available_models(refresh_strategy, &http_client_factory)
                    .await;
                loop {
                    let (scope, selected, available_models) = self
                        .current_snapshot(|state| {
                            (
                                state.scope(),
                                state.select_model_info(
                                    model,
                                    self.endpoint_client.has_authoritative_catalog(),
                                ),
                                state.available_models.for_auth(self.uses_codex_catalog()),
                            )
                        })
                        .await;
                    let model_info = self.construct_model_info(model, selected, config).await;
                    if self.scope_is_current(&scope).await {
                        let refresh_error = match refreshed {
                            Err(error) => Some(error),
                            Ok(refreshed)
                                if refresh_strategy != RefreshStrategy::Offline
                                    && refreshed != scope =>
                            {
                                Some(catalog_scope_changed())
                            }
                            Ok(_) => None,
                        };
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
            self.current_snapshot(|state| state.remote_models.clone())
                .await
        })
    }

    fn try_get_remote_models(&self) -> Result<Vec<ModelInfo>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        self.try_current_snapshot(|state| state.remote_models.clone())
    }

    fn try_list_models_shared(&self) -> Result<Arc<Vec<ModelPreset>>, TryLockError> {
        self.model_catalog_activity.note_activity_without_waiting();
        self.try_current_snapshot(|state| {
            state.available_models.for_auth(self.uses_codex_catalog())
        })
    }

    fn get_model_info<'a>(
        &'a self,
        model: &'a str,
        config: &'a ModelsManagerConfig,
    ) -> ModelsManagerFuture<'a, ModelInfo> {
        Box::pin(
            async move {
                self.note_catalog_activity(RefreshStrategy::Offline).await;
                loop {
                    let (scope, selected) = self
                        .current_snapshot(|state| {
                            (
                                state.scope(),
                                state.select_model_info(
                                    model,
                                    self.endpoint_client.has_authoritative_catalog(),
                                ),
                            )
                        })
                        .await;
                    let info = self.construct_model_info(model, selected, config).await;
                    if self.scope_is_current(&scope).await {
                        return info;
                    }
                }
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

    fn hint_etag(self: Arc<Self>, etag: String, http_client_factory: HttpClientFactory) {
        self.submit_etag_notice(etag, http_client_factory);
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
        let refreshed = self
            .refresh_available_models(refresh_strategy, &http_client_factory)
            .await?;
        let (scope, models) = self
            .current_snapshot(|state| (state.scope(), state.remote_models.clone()))
            .await;
        if refresh_strategy != RefreshStrategy::Offline && scope != refreshed {
            return Err(catalog_scope_changed());
        }
        Ok(ModelsResponse { models })
    }

    /// Seed provider-owned discovery before sharing this manager with consumers.
    pub fn with_discovered_catalog(mut self, models: Vec<ModelInfo>, remaining: Duration) -> Self {
        if self.endpoint_client.has_authoritative_catalog() {
            let nonempty = !models.is_empty();
            let normalized = normalize_model_catalog_with_rejections(models);
            if nonempty && normalized.models.is_empty() {
                tracing::warn!("ignoring nonempty discovery seed with no usable definitions");
            } else {
                let state = self.state.get_mut();
                state.replace_catalog(normalized);
                state.fresh_until = Some(Instant::now() + remaining.min(self.cache_manager.ttl()));
            }
        }
        self
    }

    fn submit_etag_notice(self: Arc<Self>, etag: String, http_client_factory: HttpClientFactory) {
        let should_start_worker = {
            let mut state = self
                .etag_refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let identity = self.cache_manager.current_identity();
            // Auth can switch before any catalog consumer has reset ModelState.
            // Bind that hint to the scope that will be installed on the reset.
            let scope = CatalogScope {
                generation: state.installed_scope.generation
                    + u64::from(identity != state.installed_scope.identity),
                identity,
            };
            // Only the latest notice for the same request authority can subsume
            // this hint. Opaque ETags can be identical across accounts.
            if state
                .pending
                .as_ref()
                .or(state.active.as_ref())
                .is_some_and(|latest| {
                    latest.scope == scope
                        && latest.etag == etag
                        && latest.http_client_factory == http_client_factory
                })
            {
                return;
            }
            let revalidate_if_equal = state.pending.as_ref().is_some_and(|pending| {
                pending.scope == scope && (pending.revalidate_if_equal || pending.etag != etag)
            });
            state.pending = Some(EtagRefreshNotice {
                scope,
                etag,
                http_client_factory,
                revalidate_if_equal,
            });
            if state.worker_running {
                self.etag_refresh_changed.notify_waiters();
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
        reason = "Serializes model catalog refresh transactions across network awaits"
    )]
    async fn run_etag_refresh_worker(self: Arc<Self>, mut exit_guard: EtagRefreshWorkerExitGuard) {
        loop {
            {
                let mut state = self
                    .etag_refresh
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.active = None;
                if state.pending.is_none() {
                    state.worker_running = false;
                    exit_guard.disarm();
                    drop(state);
                    self.etag_refresh_idle.notify_waiters();
                    return;
                }
            }

            // Leave the notice replaceable while queued behind another refresh.
            let mut transaction = self.refresh_gate.lock().await;
            let notice = {
                let mut state = self
                    .etag_refresh
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let notice = state
                    .pending
                    .take()
                    .expect("only this worker takes pending hints");
                state.active = Some(notice.clone());
                notice
            };
            let retry_at = self.handle_etag_notice(&notice, &mut transaction).await;
            drop(transaction);
            if let Some(retry_at) = retry_at {
                let changed = self.etag_refresh_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let deferred = {
                    let mut state = self
                        .etag_refresh
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if state.pending.is_none() && state.installed_scope == notice.scope {
                        state.pending = Some(notice);
                        true
                    } else {
                        false
                    }
                };
                if deferred {
                    // Do not hold the refresh gate during cooldown: ordinary
                    // requests and a newer hint still get a chance to run.
                    tokio::select! {
                        () = tokio::time::sleep_until(retry_at) => {}
                        () = changed => {}
                    }
                }
            }
        }
    }

    async fn handle_etag_notice(
        &self,
        notice: &EtagRefreshNotice,
        transaction: &mut ModelsRefreshState,
    ) -> Option<Instant> {
        let (scope, current_etag) = self
            .current_snapshot(|state| (state.scope(), state.etag.clone()))
            .await;
        // A lone equal validator is not a reason to renew freshness. It
        // cannot, however, erase a different hint waiting behind the gate.
        if scope != notice.scope
            || (!notice.revalidate_if_equal
                && current_etag.as_deref() == Some(notice.etag.as_str()))
        {
            return None;
        }

        if let Some(failure) = transaction.failure.as_ref()
            && failure.matches(
                &scope,
                current_etag.as_deref(),
                Some(&notice.etag),
                &notice.http_client_factory,
            )
        {
            return Some(failure.retry_at);
        }

        let client_version = crate::client_version_to_whole();
        let write_basis = self.capture_write_basis(&client_version, &scope).await;
        if !self.scope_is_current(&scope).await {
            return None;
        }
        transaction.request_generation += 1;
        match self.refresh_for_etag_notice(notice, &scope, current_etag.as_deref()).await {
            Ok(Some(persistence)) => {
                self.commit_catalog_persistence(&scope, client_version, write_basis, persistence)
                    .await;
                transaction.failure = None;
            }
            Ok(None) => {}
            Err(err) => {
                if self.scope_is_current(&scope).await {
                    error!("failed to refresh available models: {err}");
                    transaction.failure = Some(ModelsRefreshFailure {
                        scope,
                        request_etag: current_etag,
                        notice_etag: Some(notice.etag.clone()),
                        cache_file_was_missing: false,
                        http_client_factory: notice.http_client_factory.clone(),
                        retry_at: Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN,
                        error: Some(err),
                    });
                }
            }
        }
        // A dispatched hint is complete even on failure. Only a new hint
        // deferred by an existing cooldown is retried.
        None
    }

    async fn refresh_for_etag_notice(
        &self,
        notice: &EtagRefreshNotice,
        scope: &CatalogScope,
        current_etag: Option<&str>,
    ) -> CoreResult<Option<CatalogPersistence>> {
        match self
            .fetch_models(&notice.http_client_factory, current_etag, &scope.identity)
            .await?
        {
            ModelsFetchResult::Modified { models, etag } => {
                if !self.scope_is_current(scope).await {
                    return Ok(None);
                }
                let catalog = self.prepare_catalog(models.clone()).await?;
                let mut model = self.state.write().await;
                // Only the endpoint is authoritative; newer hints can request
                // another validation but cannot veto this scoped response.
                if self.scope_matches(&model, scope) {
                    model.install_catalog(
                        catalog,
                        etag.clone(),
                        Some(Instant::now() + self.cache_manager.ttl()),
                    );
                    return Ok(Some(CatalogPersistence::Save { models, etag }));
                }
            }
            ModelsFetchResult::NotModified => {
                let etag = current_etag.ok_or_else(missing_request_validator)?;
                let mut model = self.state.write().await;
                if self.scope_matches(&model, scope) && model.etag.as_deref() == Some(etag) {
                    model.fresh_until = Some(Instant::now() + self.cache_manager.ttl());
                    return Ok(Some(CatalogPersistence::Renew {
                        etag: etag.to_owned(),
                    }));
                }
            }
        }
        Ok(None)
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
    ) -> CoreResult<CatalogScope> {
        if refresh_strategy != RefreshStrategy::Online
            && let Some(scope) = self.fresh_scope().await
        {
            return Ok(scope);
        }
        let mut cache_observation = None;
        if refresh_strategy == RefreshStrategy::OnlineIfUncached
            && !self.endpoint_client.has_authoritative_catalog()
            && !self.endpoint_client.has_command_auth()
            && let Ok(refresh) = self.refresh_gate.try_lock()
        {
            // Fresh disk hits need no request authentication. Do not hold the
            // gate across the auth eligibility check for a cache miss.
            if let Some(scope) = self.fresh_scope().await {
                return Ok(scope);
            }
            let (scope, etag) = self
                .current_snapshot(|state| (state.scope(), state.etag.clone()))
                .await;
            if !refresh.failure.as_ref().is_some_and(|failure| {
                failure.cache_file_was_missing
                    && failure.matches(&scope, etag.as_deref(), None, http_client_factory)
            }) {
                let mut snapshot = match self.load_disk_candidate(&scope, etag.is_none()).await {
                    Ok(snapshot) => snapshot,
                    Err(err) => {
                        error!("models cache unavailable before auth eligibility: {err}");
                        None
                    }
                };
                if let Some(snapshot) = snapshot.as_mut() {
                    match self.apply_fresh_disk_candidate(&scope, snapshot).await {
                        Ok(true) => return Ok(scope),
                        Ok(false) => {}
                        Err(err) => error!("models cache catalog rejected: {err}"),
                    }
                }
                cache_observation = Some(DiskCacheObservation {
                    scope,
                    request_generation: refresh.request_generation,
                    snapshot,
                });
            }
        }
        if refresh_strategy == RefreshStrategy::Offline || !self.should_refresh_models().await {
            let scope = self.current_snapshot(ModelState::scope).await;
            if refresh_strategy != RefreshStrategy::Online
                && let Ok(mut refresh) = self.refresh_gate.try_lock()
                && !cache_observation.as_ref().is_some_and(|observation| {
                    observation.scope == scope
                        && observation.request_generation == refresh.request_generation
                })
                && (refresh_strategy != RefreshStrategy::Offline
                    || !refresh.offline_cache_miss.as_ref().is_some_and(|(observed_scope, retry_at)| {
                        observed_scope == &scope && Instant::now() < *retry_at
                    }))
            {
                match self.try_load_fresh_cache(&scope).await {
                    Ok(false) if refresh_strategy == RefreshStrategy::Offline => {
                        refresh.offline_cache_miss =
                            Some((scope.clone(), Instant::now() + OFFLINE_CACHE_MISS_TTL));
                    }
                    Ok(_) => refresh.offline_cache_miss = None,
                    Err(err) => {
                        error!("models cache unavailable; retaining eligible memory catalog: {err}");
                    }
                }
            }
            return Ok(scope);
        }
        self.fetch_and_update_models(
            http_client_factory,
            refresh_strategy == RefreshStrategy::OnlineIfUncached,
            cache_observation,
        )
        .await
    }

    async fn mark_memory_unconfirmed(&self, scope: &CatalogScope) {
        let mut state = self.state.write().await;
        if self.scope_matches(&state, scope) {
            state.fresh_until = None;
            state.etag = None;
        }
    }

    async fn fresh_scope(&self) -> Option<CatalogScope> {
        let state = self.state.read().await;
        (state
            .fresh_until
            .is_some_and(|deadline| Instant::now() < deadline)
            && self
                .cache_manager
                .identity_is_current(&state.active_cache_identity))
        .then(|| state.scope())
    }

    async fn memory_is_fresh(&self) -> bool {
        self.fresh_scope().await.is_some()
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
            if let Ok(_refresh) = self.refresh_gate.try_lock() {
                let scope = self.current_snapshot(ModelState::scope).await;
                if let Err(err) = self.try_load_fresh_cache(&scope).await {
                    error!("models cache unavailable before initial refresh: {err}");
                }
            }
        }
        if strategy != RefreshStrategy::Online && self.memory_is_fresh().await {
            self.model_catalog_activity.note_activity_without_waiting();
        } else {
            self.model_catalog_activity.note_activity().await;
        }
    }

    async fn publish_catalog(
        &self,
        scope: &CatalogScope,
        catalog: NormalizedModelCatalog,
        etag: Option<String>,
        fresh_until: Option<Instant>,
    ) -> bool {
        let mut state = self.state.write().await;
        if !self.scope_matches(&state, scope) {
            return false;
        }
        state.install_catalog(catalog, etag, fresh_until);
        true
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes model catalog and cache refresh transactions across network and disk awaits"
    )]
    async fn fetch_and_update_models(
        &self,
        http_client_factory: &HttpClientFactory,
        use_cache: bool,
        cache_observation: Option<DiskCacheObservation>,
    ) -> CoreResult<CatalogScope> {
        let mut refresh = self.refresh_gate.lock().await;
        if use_cache && let Some(scope) = self.fresh_scope().await {
            return Ok(scope);
        }
        // Command auth may populate or rotate the identity on a cold refresh.
        // Resolve it before selecting an identity-scoped body or ETag; the
        // endpoint then fences dispatch against this identity without reloading.
        if self.endpoint_client.has_command_auth()
            && let Some(auth_manager) = self.auth_manager()
        {
            let _ = auth_manager.auth().await;
        }
        let (scope, mut current_etag) = self
            .current_snapshot(|state| (state.scope(), state.etag.clone()))
            .await;
        let client_version = crate::client_version_to_whole();
        let mut disk_catalog = None;
        let mut write_basis = None;
        let mut cache_file_was_missing = false;
        let cache_observation = cache_observation.filter(|observation| {
            observation.scope == scope
                && observation.request_generation == refresh.request_generation
        });
        if use_cache
            && cache_observation.is_none()
            && let Some(failure) = refresh.failure.as_ref()
            && failure.cache_file_was_missing
            && failure.matches(&scope, current_etag.as_deref(), None, http_client_factory)
            && self.cache_manager.cache_file_still_missing(&scope.identity).await
            && self.scope_is_current(&scope).await
            && Instant::now() < failure.retry_at
            && let Some(error) = failure.error.as_ref().and_then(replay_discovery_error)
        {
            return Err(error);
        }
        // Explicit Online ignores disk freshness, but can still revalidate the
        // matching persisted body. Keep expired entries private until a 304.
        let inspect_disk = use_cache || current_etag.is_none();
        if inspect_disk {
            let snapshot = match cache_observation {
                Some(observation) => Ok(observation.snapshot),
                None => self.load_disk_candidate(&scope, current_etag.is_none()).await,
            };
            match snapshot {
                Ok(Some(snapshot)) => {
                    cache_file_was_missing = snapshot.file_was_missing();
                    write_basis = snapshot.write_basis;
                    let fresh_until = snapshot
                        .remaining_freshness
                        .map(|remaining| Instant::now() + remaining);
                    if let Some(cache) = snapshot.cache
                        && ((use_cache && fresh_until.is_some())
                            || (current_etag.is_none() && cache.etag.is_some()))
                    {
                        let disk_etag = cache.etag;
                        match self.prepare_catalog(cache.models).await {
                            Ok(catalog) if use_cache && fresh_until.is_some() => {
                                if !self
                                    .publish_catalog(
                                        &scope,
                                        catalog,
                                        disk_etag.clone(),
                                        fresh_until,
                                    )
                                    .await
                                {
                                    return Err(catalog_scope_changed());
                                }
                                if fresh_until.is_some_and(|deadline| Instant::now() < deadline) {
                                    return Ok(scope);
                                }
                                // It aged out during preparation, but that exact
                                // representation is retained for revalidation.
                                current_etag = disk_etag;
                            }
                            Ok(catalog) if disk_etag.is_some() => {
                                current_etag = disk_etag;
                                disk_catalog = Some(catalog);
                            }
                            Ok(_) => {}
                            Err(err) => error!("models cache catalog rejected: {err}"),
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => error!("models cache unavailable; fetching remote models: {err}"),
            }
        }

        if use_cache
            && let Some(failure) = refresh.failure.as_ref()
            && failure.matches(&scope, current_etag.as_deref(), None, http_client_factory)
            && self.scope_is_current(&scope).await
            && Instant::now() < failure.retry_at
            && let Some(error) = failure.error.as_ref().and_then(replay_discovery_error)
        {
            return Err(error);
        }
        if !inspect_disk {
            write_basis = self.capture_write_basis(&client_version, &scope).await;
        }
        if !self.scope_is_current(&scope).await {
            return Err(catalog_scope_changed());
        }
        refresh.request_generation += 1;
        let result = async {
            match self
                .fetch_models(
                    http_client_factory,
                    current_etag.as_deref(),
                    &scope.identity,
                )
                .await?
            {
                ModelsFetchResult::Modified { models, etag } => {
                    if !self.scope_is_current(&scope).await {
                        return Err(catalog_scope_changed());
                    }
                    let catalog = self.prepare_catalog(models.clone()).await?;
                    if !self
                        .publish_catalog(
                            &scope,
                            catalog,
                            etag.clone(),
                            Some(Instant::now() + self.cache_manager.ttl()),
                        )
                        .await
                    {
                        return Err(catalog_scope_changed());
                    }
                    Ok(CatalogPersistence::Save { models, etag })
                }
                ModelsFetchResult::NotModified => {
                    let etag = current_etag.as_ref().ok_or_else(missing_request_validator)?;
                    if !self.accept_not_modified(&scope, etag, disk_catalog).await {
                        return Err(catalog_scope_changed());
                    }
                    Ok(CatalogPersistence::Renew { etag: etag.clone() })
                }
            }
        }
        .await;
        match result {
            Ok(persistence) => {
                self.commit_catalog_persistence(&scope, client_version, write_basis, persistence)
                    .await;
                refresh.failure = None;
                if self.scope_is_current(&scope).await {
                    Ok(scope)
                } else {
                    Err(catalog_scope_changed())
                }
            }
            Err(error) => {
                if !self.scope_is_current(&scope).await {
                    return Err(catalog_scope_changed());
                }
                let replay = replay_discovery_error(&error);
                refresh.failure = Some(ModelsRefreshFailure {
                    scope,
                    request_etag: current_etag,
                    notice_etag: None,
                    cache_file_was_missing,
                    http_client_factory: http_client_factory.clone(),
                    retry_at: Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN,
                    error: replay,
                });
                Err(error)
            }
        }
    }

    async fn accept_not_modified(
        &self,
        scope: &CatalogScope,
        etag: &str,
        disk_catalog: Option<NormalizedModelCatalog>,
    ) -> bool {
        let mut state = self.state.write().await;
        if !self.scope_matches(&state, scope) {
            return false;
        }
        let fresh_until = Some(Instant::now() + self.cache_manager.ttl());
        if let Some(catalog) = disk_catalog {
            state.install_catalog(catalog, Some(etag.to_owned()), fresh_until);
        } else if state.etag.as_deref() == Some(etag) {
            state.fresh_until = fresh_until;
        } else {
            return false;
        }
        true
    }

    async fn capture_write_basis(
        &self,
        version: &str,
        scope: &CatalogScope,
    ) -> Option<crate::cache::CacheWriteBasis> {
        match self
            .cache_manager
            .write_basis_for_identity(version, &scope.identity)
            .await
        {
            Ok(basis) => Some(basis),
            Err(err) => {
                error!("failed to capture models cache revision before refresh: {err}");
                None
            }
        }
    }

    async fn commit_catalog_persistence(
        &self,
        scope: &CatalogScope,
        client_version: String,
        write_basis: Option<crate::cache::CacheWriteBasis>,
        persistence: CatalogPersistence,
    ) {
        let Some(write_basis) = write_basis else {
            return;
        };
        match persistence {
            CatalogPersistence::Save { models, etag } => {
                self.persist_catalog(scope, &models, etag, client_version, &write_basis)
                    .await;
            }
            CatalogPersistence::Renew { etag } => {
                self.renew_catalog(scope, &etag, &client_version, &write_basis)
                    .await;
            }
        }
    }

    async fn persist_catalog(
        &self,
        scope: &CatalogScope,
        models: &[ModelInfo],
        etag: Option<String>,
        version: String,
        write_basis: &crate::cache::CacheWriteBasis,
    ) {
        if self
            .cache_manager
            .persist_cache_for_identity_outcome(models, etag, version, &scope.identity, write_basis)
            .await
            == crate::cache::CacheWriteOutcome::RevisionConflict
        {
            self.mark_memory_unconfirmed(scope).await;
        }
    }

    async fn renew_catalog(
        &self,
        scope: &CatalogScope,
        etag: &str,
        version: &str,
        write_basis: &crate::cache::CacheWriteBasis,
    ) {
        if let Err(err) = self
            .cache_manager
            .renew_cache_ttl_for_identity_if_unchanged(version, etag, &scope.identity, write_basis)
            .await
        {
            error!("failed to renew cache TTL after conditional refresh: {err}");
            if err.kind() == std::io::ErrorKind::InvalidData {
                self.mark_memory_unconfirmed(scope).await;
            }
        }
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
        match &result {
            ModelsFetchResult::Modified { models, .. } => {
                validate_catalog_capabilities(models).map_err(CodexErr::InvalidRequest)?;
            }
            ModelsFetchResult::NotModified if etag.is_none() => {
                return Err(CodexErr::InvalidRequest(
                    "model discovery returned Not Modified without a request validator".into(),
                ));
            }
            ModelsFetchResult::NotModified => {}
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

    fn uses_codex_catalog(&self) -> bool {
        self.auth_manager()
            .is_some_and(AuthManager::current_auth_uses_codex_backend)
    }

    async fn current_snapshot<T>(&self, snapshot: impl Fn(&ModelState) -> T) -> T {
        loop {
            {
                let state = self.state.read().await;
                if self
                    .cache_manager
                    .identity_is_current(&state.active_cache_identity)
                {
                    let value = snapshot(&state);
                    if self
                        .cache_manager
                        .identity_is_current(&state.active_cache_identity)
                    {
                        return value;
                    }
                }
            }
            self.ensure_current_cache_identity().await;
        }
    }

    fn try_current_snapshot<T>(
        &self,
        snapshot: impl Fn(&ModelState) -> T,
    ) -> Result<T, TryLockError> {
        loop {
            self.try_ensure_current_cache_identity()?;
            let state = self.state.try_read()?;
            if self
                .cache_manager
                .identity_is_current(&state.active_cache_identity)
            {
                let value = snapshot(&state);
                if self
                    .cache_manager
                    .identity_is_current(&state.active_cache_identity)
                {
                    return Ok(value);
                }
            }
        }
    }

    fn scope_matches(&self, state: &ModelState, scope: &CatalogScope) -> bool {
        state.is_in_scope(scope) && self.cache_manager.identity_is_current(&scope.identity)
    }

    async fn scope_is_current(&self, scope: &CatalogScope) -> bool {
        let state = self.state.read().await;
        self.scope_matches(&state, scope)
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
        self.reset_for_cache_identity(&mut state, current_identity.clone());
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
        self.reset_for_cache_identity(&mut state, self.cache_manager.current_identity());
        Ok(())
    }

    fn reset_for_cache_identity(&self, state: &mut ModelState, identity: String) {
        if state.active_cache_identity == identity {
            return;
        }
        let mut etag_refresh = self
            .etag_refresh
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Re-read after taking the notice lock so submission and reset observe
        // auth in the same order, rather than installing a stale captured value.
        if state.reset_for_cache_identity(self.cache_manager.current_identity(), || {
            self.endpoint_client.has_authoritative_catalog()
        }) {
            etag_refresh.installed_scope = state.scope();
            self.etag_refresh_changed.notify_waiters();
            info!(
                mismatch_category = "provider_cache_identity",
                "models cache: reset identity-scoped in-memory catalog"
            );
        }
    }

    async fn prepare_catalog(&self, models: Vec<ModelInfo>) -> CoreResult<NormalizedModelCatalog> {
        let nonempty = !models.is_empty();
        let normalized = normalize_model_catalog_with_rejections(models);
        if nonempty && normalized.models.is_empty() {
            // Quarantine is not an empty response. Do not publish a fallback
            // or attach the rejected representation's validator to it.
            return Err(CodexErr::InvalidRequest(
                "nonempty model discovery catalog contained no usable definitions".into(),
            ));
        }
        if self.endpoint_client.has_authoritative_catalog() {
            // Discovery explicitly establishes membership, including zero models.
            return Ok(normalized);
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
        Ok(if should_use_remote_models_only {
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
        })
    }

    async fn load_disk_candidate(
        &self,
        scope: &CatalogScope,
        allow_expired: bool,
    ) -> CoreResult<Option<crate::cache::ModelsCacheSnapshot>> {
        let _timer =
            codex_otel::start_global_timer("codex.remote_models.load_cache.duration_ms", &[]);
        let client_version = crate::client_version_to_whole();
        Ok(self
            .cache_manager
            .load_snapshot_for_identity(&client_version, &scope.identity, allow_expired)
            .await?)
    }

    async fn try_load_fresh_cache(&self, scope: &CatalogScope) -> CoreResult<bool> {
        if self.fresh_scope().await.as_ref() == Some(scope) {
            return Ok(true);
        }
        let _timer =
            codex_otel::start_global_timer("codex.remote_models.load_cache.duration_ms", &[]);
        let Some(mut snapshot) = self
            .cache_manager
            .load_fresh_for_identity(&crate::client_version_to_whole(), &scope.identity)
            .await?
        else {
            return Ok(false);
        };
        self.apply_fresh_disk_candidate(scope, &mut snapshot).await
    }

    async fn apply_fresh_disk_candidate(
        &self,
        scope: &CatalogScope,
        snapshot: &mut ModelsCacheSnapshot,
    ) -> CoreResult<bool> {
        let Some(remaining) = snapshot.remaining_freshness.take() else {
            return Ok(false);
        };
        let Some(cache) = snapshot.cache.take() else {
            return Ok(false);
        };
        // Carry the disk deadline across policy preparation and publication.
        let deadline = Instant::now() + remaining;
        let models_count = cache.models.len();
        let catalog = self.prepare_catalog(cache.models).await?;
        if !self
            .publish_catalog(scope, catalog, cache.etag.clone(), Some(deadline))
            .await
        {
            return Ok(false);
        }
        info!(models_count, etag = ?cache.etag, "models cache: cache entry applied");
        Ok(Instant::now() < deadline)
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
            self.model_catalog_activity.note_activity_without_waiting();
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
            self.model_catalog_activity.note_activity_without_waiting();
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
            Ok(ModelsResponse {
                models: self.get_remote_models().await,
            })
        })
    }

    fn get_remote_models(&self) -> ModelsManagerFuture<'_, Vec<ModelInfo>> {
        Box::pin(async {
            self.model_catalog_activity.note_activity_without_waiting();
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
                self.model_catalog_activity.note_activity_without_waiting();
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

    fn hint_etag(self: Arc<Self>, _etag: String, _http_client_factory: HttpClientFactory) {}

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
        .map(|model| model.model.clone())
        .ok_or_else(|| CodexErr::Fatal(
            "model catalog does not establish a Codex-compatible default; set an explicit model or model_catalog_json".to_string()
        ))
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
    if let Some(instructions) = &config.base_instructions {
        let mut info = remote.unwrap_or_else(|| {
            model_info::model_info_from_slug_with_base_instructions(model, instructions.clone())
        });
        info.slug = model.to_owned();
        return model_info::with_config_overrides(info, config);
    }

    // Fallback and default-backed descriptors may read an explicit policy file
    // override. The worker receives only the selected model, not the catalog guard.
    let mut info = match remote {
        Some(remote) if !remote.uses_default_base_instructions => remote,
        remote => {
            let model = model.to_string();
            tokio::task::spawn_blocking(move || {
                if let Some(mut info) = remote {
                    model_info::refresh_default_base_instructions(&mut info);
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
    // Resolve local styles before restoring the requested spelling for the
    // actual request. The canonical ID can carry styles through an alias.
    model_info::apply_local_personality_messages(&mut info, model);
    if info.slug != model {
        info.slug = model.to_owned();
    }
    model_info::with_config_overrides(info, config)
}


#[cfg(test)]
mod discovery_default_tests {
    use super::*;

    #[test]
    fn unknown_models_are_listed_but_never_selected_automatically() -> CoreResult<()> {
        let unknown = ModelInfo::from_public_model_id("gpt-audio".to_owned());
        let mut verified = unknown.clone();
        verified.slug = "verified-fixture".to_owned();
        verified.used_fallback_model_metadata = false;

        let models = [unknown.clone(), verified];
        let via_snapshot = AvailableModelPresets::from_normalized(&models).for_auth(false);
        let via_list = build_available_models_for_auth(models.into(), false);
        for presets in [via_snapshot.as_slice(), via_list.as_slice()] {
            assert!(requested_model_is_available(Some("gpt-audio"), presets));
            assert_eq!(default_model_from_available(presets)?, "verified-fixture");
        }

        let only_unknown = AvailableModelPresets::from_normalized(&[unknown]).for_auth(false);
        assert!(default_model_from_available(only_unknown.as_slice()).is_err());
        assert!(requested_model_is_available(Some("gpt-audio"), only_unknown.as_slice()));
        Ok(())
    }
}
