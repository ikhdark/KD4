use super::cache::ModelsCacheManager;
use crate::ModelsManagerConfig;
use crate::model_info;
use codex_http_client::HttpClientFactory;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ModelsResponse;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::error;
use tracing::info;

const MODEL_CACHE_FILE: &str = "models_cache.json";
const DEFAULT_MODEL_CACHE_TTL: Duration = Duration::from_secs(300);
// The periodic worker revalidates this long before the catalog expires, so its
// conditional fetch settles while consumers still read the fresh snapshot.
// Expiry itself is unchanged: an unrevalidated catalog is never served past it.
const MODEL_REFRESH_AHEAD_MARGIN: Duration = Duration::from_secs(30);
const MODEL_REFRESH_FAILURE_COOLDOWN: Duration = Duration::from_secs(1);

/// The fixed endpoint owns auth and transport; the manager owns publication.
pub trait ModelsEndpointClient: fmt::Debug + Send + Sync {
    /// Resolve required credentials if the provider has not loaded them yet.
    fn prepare_auth(&self) -> ModelsEndpointFuture<'_, CoreResult<()>>;

    /// Validate the credentials actually sent against the catalog identity and ETag.
    fn list_models_for_identity<'a>(
        &'a self,
        client_version: &'a str,
        http_client_factory: HttpClientFactory,
        etag: Option<&'a str>,
        expected_identity: &'a str,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsFetchResult>>;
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

/// Resolves the complete provider/auth/account identity used by the disk cache.
///
/// The resolver is evaluated for every cache operation so an account or
/// workspace switch cannot keep using the identity captured at construction.
pub type ModelsCacheIdentity = Arc<dyn Fn() -> String + Send + Sync>;

/// Demand signal for the periodic worker. Both use the same refresh gate.
#[derive(Debug)]
pub struct ModelCatalogActivity {
    activated: watch::Sender<bool>,
}

impl ModelCatalogActivity {
    fn new() -> Self {
        Self {
            activated: watch::channel(false).0,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.activated.subscribe()
    }

    fn note_activity(&self) {
        self.activated.send_replace(true);
    }
}

pub struct ModelCatalogSelection {
    pub model_info: ModelInfo,
    pub available_models: Arc<Vec<ModelPreset>>,
}

pub type SharedModelsManager = Arc<OpenAiModelsManager>;

/// The single in-memory model catalog for the ChatGPT Codex provider.
#[derive(Debug)]
pub struct OpenAiModelsManager {
    state: RwLock<ModelState>,
    // Serialize cache loads, discovery, publication and persistence.
    refresh_gate: tokio::sync::Mutex<RefreshGate>,
    cache_manager: ModelsCacheManager,
    endpoint_client: Arc<dyn ModelsEndpointClient>,
    model_catalog_activity: Arc<ModelCatalogActivity>,
}

#[derive(Debug, Default)]
struct RefreshGate {
    last_failure: Option<ModelsRefreshFailure>,
    // The cache write the previous refresh validated and left to its own job.
    // The next refresh settles it before reading the cache file.
    pending_persistence: Option<PendingCatalogPersistence>,
}

#[derive(Debug)]
struct PendingCatalogPersistence {
    scope: CatalogScope,
    renewal: bool,
    write: crate::cache::PendingCacheWrite,
}

#[derive(Debug)]
struct ModelsRefreshFailure {
    scope: CatalogScope,
    request_etag: Option<String>,
    http_client_factory: HttpClientFactory,
    retry_at: Instant,
    error: Option<CodexErr>,
}

impl ModelsRefreshFailure {
    fn matches(
        &self,
        scope: &CatalogScope,
        request_etag: Option<&str>,
        http_client_factory: &HttpClientFactory,
    ) -> bool {
        &self.scope == scope
            && self.request_etag.as_deref() == request_etag
            && &self.http_client_factory == http_client_factory
            && Instant::now() < self.retry_at
    }
}

// Rebuild typed catalog errors for cooldown callers and return the original
// error to the caller that performed the request. Unreplayable errors are not
// replaced with fabricated results.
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
        refused_before_acceptance: error.refused_before_acceptance,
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
                connection_interrupted: error.connection_interrupted,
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
    available_models: Arc<Vec<ModelPreset>>,
    etag: Option<String>,
    active_cache_identity: String,
    identity_generation: u64,
    fresh_until: Option<Instant>,
}

impl ModelState {
    fn new(active_cache_identity: String) -> Self {
        Self {
            remote_models: Vec::new(),
            rejected_slugs: Default::default(),
            available_models: Arc::new(Vec::new()),
            etag: None,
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

    fn select_model_info(&self, model: &str) -> Result<Option<ModelInfo>, ()> {
        select_model_info_with_rejections(model, &self.remote_models, &self.rejected_slugs)
            .map(Option::<&ModelInfo>::cloned)
    }

    fn replace_catalog(&mut self, normalized: NormalizedModelCatalog) {
        self.rejected_slugs = normalized.rejected_slugs;
        let remote_models = normalized.models;
        if self.remote_models == remote_models {
            return;
        }
        self.available_models = Arc::new(build_available_models(&remote_models));
        self.remote_models = remote_models;
    }

    fn reset_for_cache_identity(&mut self, cache_identity: String) -> bool {
        if self.active_cache_identity == cache_identity {
            return false;
        }

        self.remote_models.clear();
        self.rejected_slugs.clear();
        self.available_models = Arc::new(Vec::new());
        self.etag = None;
        self.fresh_until = None;
        self.active_cache_identity = cache_identity;
        self.identity_generation += 1;
        true
    }
}

impl OpenAiModelsManager {
    pub fn new(
        codex_home: PathBuf,
        endpoint_client: Arc<dyn ModelsEndpointClient>,
        cache_identity: ModelsCacheIdentity,
    ) -> Self {
        let cache_manager = ModelsCacheManager::new(
            codex_home.join(MODEL_CACHE_FILE),
            DEFAULT_MODEL_CACHE_TTL,
            cache_identity,
        );
        let state = ModelState::new(cache_manager.current_identity());
        Self {
            state: RwLock::new(state),
            refresh_gate: tokio::sync::Mutex::new(RefreshGate::default()),
            cache_manager,
            endpoint_client,
            model_catalog_activity: Arc::new(ModelCatalogActivity::new()),
        }
    }

    pub fn catalog_identity(&self) -> Option<String> {
        Some(self.cache_manager.current_identity())
    }

    pub fn model_catalog_activity(&self) -> Arc<ModelCatalogActivity> {
        Arc::clone(&self.model_catalog_activity)
    }

    /// Revalidates a catalog that is expired or within the refresh-ahead margin
    /// of expiring; a catalog fresh beyond the margin is left alone.
    pub async fn refresh_models_for_background(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<()> {
        self.refresh_available_models_ahead(&http_client_factory, MODEL_REFRESH_AHEAD_MARGIN)
            .await?;
        Ok(())
    }

    /// When the periodic worker should next call
    /// [`Self::refresh_models_for_background`]: the margin ahead of the current
    /// catalog's expiry. `None` when no unexpired catalog is installed for the
    /// current identity, where the worker keeps its ordinary interval.
    pub async fn background_refresh_due_at(&self) -> Option<Instant> {
        let state = self.state.read().await;
        let fresh_until = state
            .fresh_until
            .filter(|deadline| Instant::now() < *deadline)?;
        self.cache_manager
            .identity_is_current(&state.active_cache_identity)
            .then(|| {
                fresh_until
                    .checked_sub(MODEL_REFRESH_AHEAD_MARGIN)
                    .unwrap_or(fresh_until)
            })
    }

    pub async fn list_models(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<Vec<ModelPreset>> {
        Ok(self.list_models_shared(http_client_factory).await?.as_ref().clone())
    }

    pub async fn list_models_shared(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<Arc<Vec<ModelPreset>>> {
        let scope = self.catalog_for_consumer(&http_client_factory).await?;
        self.with_fresh_snapshot(&scope, |state| Arc::clone(&state.available_models))
            .await
    }

    pub async fn raw_model_catalog(
        &self,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<ModelsResponse> {
        let scope = self.catalog_for_consumer(&http_client_factory).await?;
        self.with_fresh_snapshot(&scope, |state| ModelsResponse {
            models: state.remote_models.clone(),
        })
        .await
    }

    pub async fn get_default_model(
        &self,
        model: &Option<String>,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<String> {
        let scope = self.catalog_for_consumer(&http_client_factory).await?;
        self.with_fresh_snapshot(&scope, |state| match model {
            Some(model) => {
                require_model(model, state.select_model_info(model))?;
                Ok(model.clone())
            }
            None => default_model_from_available(state.available_models.as_slice()),
        })
        .await?
    }

    pub async fn get_model_info(
        &self,
        model: &str,
        config: &ModelsManagerConfig,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<ModelInfo> {
        Ok(self
            .get_model_info_and_available_models(model, config, http_client_factory)
            .await?
            .model_info)
    }

    pub async fn get_model_info_and_available_models(
        &self,
        model: &str,
        config: &ModelsManagerConfig,
        http_client_factory: HttpClientFactory,
    ) -> CoreResult<ModelCatalogSelection> {
        let scope = self.catalog_for_consumer(&http_client_factory).await?;
        let (selected, available_models) = self
            .with_fresh_snapshot(&scope, |state| {
                (state.select_model_info(model), Arc::clone(&state.available_models))
            })
            .await?;
        let mut model_info =
            construct_model_info_from_selected(require_model(model, selected)?, config).await?;
        // Local prompt preparation may yield across a new catalog publication.
        let unchanged = self
            .with_fresh_snapshot(&scope, |state| {
                Arc::ptr_eq(&state.available_models, &available_models)
            })
            .await?;
        if !unchanged {
            return Err(CodexErr::InvalidRequest(
                "model catalog changed while preparing model metadata; retry the request".into(),
            ));
        }
        model_info.catalog_identity = Some(scope.identity);
        Ok(ModelCatalogSelection {
            model_info,
            available_models,
        })
    }

    async fn catalog_for_consumer(
        &self,
        http_client_factory: &HttpClientFactory,
    ) -> CoreResult<CatalogScope> {
        self.model_catalog_activity.note_activity();
        self.refresh_available_models(http_client_factory).await
    }

    async fn with_fresh_snapshot<T>(
        &self,
        scope: &CatalogScope,
        read: impl FnOnce(&ModelState) -> T,
    ) -> CoreResult<T> {
        let state = self.state.read().await;
        if !self.scope_matches(&state, scope) {
            return Err(catalog_scope_changed());
        }
        if state.fresh_until.is_none_or(|until| Instant::now() >= until) {
            return Err(CodexErr::InvalidRequest(
                "model catalog is no longer fresh; retry to revalidate it".into(),
            ));
        }
        let value = read(&state);
        if !self.cache_manager.identity_is_current(&scope.identity) {
            return Err(catalog_scope_changed());
        }
        Ok(value)
    }

    async fn mark_memory_unconfirmed(&self, scope: &CatalogScope) {
        let mut state = self.state.write().await;
        if self.scope_matches(&state, scope) {
            state.fresh_until = None;
            state.etag = None;
        }
    }

    /// The current scope when its catalog stays fresh for longer than `margin`.
    async fn fresh_scope(&self, margin: Duration) -> Option<CatalogScope> {
        let state = self.state.read().await;
        (state
            .fresh_until
            .is_some_and(|deadline| Instant::now() + margin < deadline)
            && self
                .cache_manager
                .identity_is_current(&state.active_cache_identity))
        .then(|| state.scope())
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

    async fn refresh_available_models(
        &self,
        http_client_factory: &HttpClientFactory,
    ) -> CoreResult<CatalogScope> {
        self.refresh_available_models_ahead(http_client_factory, Duration::ZERO)
            .await
    }

    /// `refresh_ahead` only moves the point at which revalidation starts: a
    /// catalog within that margin of expiry takes the same conditional fetch,
    /// scope checks and persistence as an expired one.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes model catalog and cache refresh transactions across network and disk awaits"
    )]
    async fn refresh_available_models_ahead(
        &self,
        http_client_factory: &HttpClientFactory,
        refresh_ahead: Duration,
    ) -> CoreResult<CatalogScope> {
        if let Some(scope) = self.fresh_scope(refresh_ahead).await {
            return Ok(scope);
        }
        let mut gate = self.refresh_gate.lock().await;
        if let Some(scope) = self.fresh_scope(refresh_ahead).await {
            return Ok(scope);
        }
        // This refresh must observe the previous one's cache write, not
        // conflict with it.
        self.settle_catalog_persistence(&mut gate).await;

        self.endpoint_client.prepare_auth().await?;
        let (scope, mut current_etag) = self
            .current_snapshot(|state| (state.scope(), state.etag.clone()))
            .await;
        let client_version = crate::client_version_to_whole();
        let mut disk_catalog = None;
        let mut write_basis = None;
        match self.cache_manager.load_snapshot_for_identity(&client_version, &scope.identity).await {
            Ok(Some(snapshot)) => {
                write_basis = snapshot.write_basis;
                let fresh_until = snapshot
                    .remaining_freshness
                    .map(|remaining| Instant::now() + remaining);
                if let Some(cache) = snapshot.cache {
                    match prepare_catalog(cache.models) {
                        // Ahead of expiry, a cache entry replaces the fetch only
                        // if another process refreshed it. This process's own
                        // entry expires a write latency after the in-memory
                        // catalog, so it must outlast twice the margin.
                        Ok(catalog)
                            if fresh_until.is_some_and(|until| {
                                Instant::now() + refresh_ahead * 2 < until
                            }) =>
                        {
                            if !self.publish_catalog(
                                &scope,
                                catalog,
                                cache.etag.clone(),
                                fresh_until,
                            ).await {
                                return Err(catalog_scope_changed());
                            }
                            if fresh_until.is_some_and(|until| Instant::now() < until) {
                                return Ok(scope);
                            }
                            // The exact representation aged out while being installed.
                            current_etag = cache.etag;
                        }
                        Ok(catalog) if current_etag.is_none() && cache.etag.is_some() => {
                            current_etag = cache.etag;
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

        if !self.scope_is_current(&scope).await {
            return Err(catalog_scope_changed());
        }
        if let Some(failure) = gate.last_failure.as_ref()
            && failure.matches(&scope, current_etag.as_deref(), http_client_factory)
            && let Some(error) = failure.error.as_ref().and_then(replay_discovery_error)
        {
            return Err(error);
        }

        let result = async {
            match self.fetch_models(http_client_factory, current_etag.as_deref(), &scope.identity)
                .await?
            {
                ModelsFetchResult::Modified { models, etag } => {
                    let catalog = prepare_catalog(models.clone())?;
                    if !self.publish_catalog(
                        &scope,
                        catalog,
                        etag.clone(),
                        Some(Instant::now() + self.cache_manager.ttl()),
                    ).await {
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
        }.await;
        match result {
            Ok(persistence) => {
                // Revision validation completes here; the write it admits is
                // optional and finishes on its own job.
                gate.pending_persistence = self
                    .commit_catalog_persistence(&scope, client_version, write_basis, persistence)
                    .await;
                gate.last_failure = None;
                self.with_fresh_snapshot(&scope, |_| ()).await?;
                Ok(scope)
            }
            Err(error) => {
                if !self.scope_is_current(&scope).await {
                    return Err(catalog_scope_changed());
                }
                gate.last_failure = Some(ModelsRefreshFailure {
                    scope,
                    request_etag: current_etag,
                    http_client_factory: http_client_factory.clone(),
                    retry_at: Instant::now() + MODEL_REFRESH_FAILURE_COOLDOWN,
                    error: replay_discovery_error(&error),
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

    /// Validates the write against the observed cache revision before
    /// returning, demoting the in-memory catalog on a conflict exactly as
    /// before. Only the admitted write itself is left to its job.
    async fn commit_catalog_persistence(
        &self,
        scope: &CatalogScope,
        client_version: String,
        write_basis: Option<crate::cache::CacheWriteBasis>,
        persistence: CatalogPersistence,
    ) -> Option<PendingCatalogPersistence> {
        let write_basis = write_basis?;
        let (renewal, write) = match persistence {
            CatalogPersistence::Save { models, etag } => (
                false,
                self.persist_catalog(scope, &models, etag, client_version, &write_basis)
                    .await,
            ),
            CatalogPersistence::Renew { etag } => (
                true,
                self.renew_catalog(scope, &etag, &client_version, &write_basis)
                    .await,
            ),
        };
        write.map(|write| PendingCatalogPersistence {
            scope: scope.clone(),
            renewal,
            write,
        })
    }

    /// Waits for the write the previous refresh started and applies the one
    /// outcome that affects memory. The caller holds the refresh gate, so no
    /// publication can have replaced the catalog this write belongs to.
    async fn settle_catalog_persistence(&self, gate: &mut RefreshGate) {
        let Some(pending) = gate.pending_persistence.as_mut() else {
            return;
        };
        // The entry stays in the gate until the wait returns, so a cancelled
        // refresh leaves it for the next one.
        let written = pending.write.finish().await;
        let Some(pending) = gate.pending_persistence.take() else {
            return;
        };
        if let Err(err) = written
            && pending.renewal
            && err.kind() == std::io::ErrorKind::InvalidData
        {
            self.mark_memory_unconfirmed(&pending.scope).await;
        }
    }

    async fn persist_catalog(
        &self,
        scope: &CatalogScope,
        models: &[ModelInfo],
        etag: Option<String>,
        version: String,
        write_basis: &crate::cache::CacheWriteBasis,
    ) -> Option<crate::cache::PendingCacheWrite> {
        let (outcome, write) = self
            .cache_manager
            .persist_cache_for_identity_outcome(models, etag, version, &scope.identity, write_basis)
            .await;
        if outcome == crate::cache::CacheWriteOutcome::RevisionConflict {
            self.mark_memory_unconfirmed(scope).await;
        }
        write
    }

    async fn renew_catalog(
        &self,
        scope: &CatalogScope,
        etag: &str,
        version: &str,
        write_basis: &crate::cache::CacheWriteBasis,
    ) -> Option<crate::cache::PendingCacheWrite> {
        match self
            .cache_manager
            .renew_cache_ttl_for_identity_if_unchanged(version, etag, &scope.identity, write_basis)
            .await
        {
            Ok(write) => write,
            Err(err) => {
                error!("failed to renew cache TTL after conditional refresh: {err}");
                if err.kind() == std::io::ErrorKind::InvalidData {
                    self.mark_memory_unconfirmed(scope).await;
                }
                None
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

    fn scope_matches(&self, state: &ModelState, scope: &CatalogScope) -> bool {
        state.is_in_scope(scope) && self.cache_manager.identity_is_current(&scope.identity)
    }

    async fn scope_is_current(&self, scope: &CatalogScope) -> bool {
        let state = self.state.read().await;
        self.scope_matches(&state, scope)
    }

    /// Reset identity-scoped in-memory state when the authoritative auth scope changes.
    async fn ensure_current_cache_identity(&self) {
        let mut state = self.state.write().await;
        if state.reset_for_cache_identity(self.cache_manager.current_identity()) {
            info!(
                mismatch_category = "provider_cache_identity",
                "models cache: reset identity-scoped in-memory catalog"
            );
        }
    }
}

fn build_available_models(models: &[ModelInfo]) -> Vec<ModelPreset> {
    let mut models: Vec<_> = models.iter().collect();
    models.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.slug.cmp(&b.slug)));
    let mut presets: Vec<_> = models.into_iter().map(ModelPreset::from).collect();
    if let Some(preset) = presets.iter_mut().find(|preset| preset.show_in_picker) {
        preset.is_default = true;
    } else if let Some(preset) = presets.first_mut() {
        preset.is_default = true;
    }
    presets
}

fn prepare_catalog(models: Vec<ModelInfo>) -> CoreResult<NormalizedModelCatalog> {
    let nonempty = !models.is_empty();
    let catalog = normalize_model_catalog_with_rejections(models);
    if nonempty && catalog.models.is_empty() {
        return Err(CodexErr::InvalidRequest(
            "nonempty model discovery catalog contained no usable definitions".into(),
        ));
    }
    Ok(catalog)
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
                entry.insert(None);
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
    if rejected_slugs.contains(model) {
        return Err(());
    }
    Ok(candidates.iter().find(|candidate| candidate.slug == model))
}

fn default_model_from_available(available: impl AsRef<[ModelPreset]>) -> CoreResult<String> {
    let available = available.as_ref();
    available
        .iter()
        .find(|model| model.is_default)
        .map(|model| model.model.clone())
        .ok_or_else(|| CodexErr::Fatal(
            "ChatGPT Codex catalog does not establish a supported default model".to_string()
        ))
}

fn require_model(model: &str, selected: Result<Option<ModelInfo>, ()>) -> CoreResult<ModelInfo> {
    match selected {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(CodexErr::InvalidRequest(format!(
            "model `{model}` is not in the current ChatGPT Codex catalog"
        ))),
        Err(()) => Err(CodexErr::InvalidRequest(format!(
            "model `{model}` was quarantined because its provider metadata is invalid or duplicated"
        ))),
    }
}

async fn construct_model_info_from_selected(
    mut model: ModelInfo,
    config: &ModelsManagerConfig,
) -> CoreResult<ModelInfo> {
    if config.base_instructions.is_none() {
        // Local prompt policy may read the live default file and cannot add
        // capabilities. Apply it to the selected copy, never to persisted rows.
        model = tokio::task::spawn_blocking(move || {
            crate::prompt_resolver::apply_prompt_policy(std::slice::from_mut(&mut model));
            model_info::apply_local_personality_messages(&mut model);
            model
        })
        .await
        .map_err(|error| std::io::Error::other(format!("model prompt worker failed: {error}")))?;
    }
    Ok(model_info::with_config_overrides(model, config))
}
