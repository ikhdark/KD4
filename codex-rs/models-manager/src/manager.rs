mod hints;
mod refresh_failure;

pub use self::hints::CatalogHintTarget;
use self::hints::HintQueue;
use self::hints::RefreshReason;
use self::refresh_failure::ModelsRefreshFailure;
use super::cache::CacheWriteOutcome;
use super::cache::ModelsCacheManager;
use crate::ModelsManagerConfig;
pub use crate::cache::ModelsCacheIdentity;
use crate::catalog::NormalizedModelCatalog;
use crate::catalog::build_available_models;
use crate::catalog::default_model_from_available;
use crate::catalog::prepare_catalog;
use crate::catalog::require_model;
use crate::catalog::validate_catalog_capabilities;
use crate::model_info::construct_model_info_from_selected;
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
    hints: std::sync::Mutex<HintQueue>,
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
    checked_hints: std::collections::BTreeMap<Option<String>, String>,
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
            checked_hints: Default::default(),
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
        if self.etag != etag {
            self.checked_hints.clear();
        }
        self.replace_catalog(catalog);
        self.etag = etag;
        self.fresh_until = fresh_until;
    }

    fn select_model_info(&self, model: &str) -> CoreResult<&ModelInfo> {
        require_model(model, &self.remote_models, &self.rejected_slugs)
    }

    fn replace_catalog(&mut self, normalized: NormalizedModelCatalog) {
        self.rejected_slugs = normalized.rejected_slugs;
        let remote_models = normalized.models;
        // Row validators are discovery state, not selectable metadata. Compare
        // the remaining fields without replacing the selection's Arc on rotation.
        if self.remote_models.len() == remote_models.len() {
            let mut changed = false;
            for (old, new) in self.remote_models.iter_mut().zip(&remote_models) {
                if old.model_etag != new.model_etag {
                    changed = true;
                    old.model_etag.clone_from(&new.model_etag);
                }
            }
            if self.remote_models == remote_models {
                if changed { self.checked_hints.clear(); }
                return;
            }
        }
        self.checked_hints.clear();
        self.available_models = Arc::new(build_available_models(&remote_models));
        self.remote_models = remote_models;
    }

    fn reset_for_cache_identity(&mut self, cache_identity: String) -> bool {
        if self.active_cache_identity == cache_identity {
            return false;
        }

        self.remote_models.clear();
        self.rejected_slugs.clear();
        self.checked_hints.clear();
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
            hints: Default::default(),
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
                state.select_model_info(model)?;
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
                (
                    state.select_model_info(model).cloned(),
                    Arc::clone(&state.available_models),
                )
            })
            .await?;
        let mut model_info = construct_model_info_from_selected(selected?, config).await?;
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
        model_info.catalog_generation = scope.generation;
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
            state.checked_hints.clear();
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

    /// Moving the deadline earlier does not bypass conditional fetch or scope
    /// checks. Only a mismatched hint bypasses both memory and disk freshness.
    async fn refresh_available_models_ahead(
        &self,
        http_client_factory: &HttpClientFactory,
        refresh_ahead: Duration,
    ) -> CoreResult<CatalogScope> {
        self.refresh_catalog(http_client_factory, RefreshReason::Deadline(refresh_ahead)).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes model catalog and cache refresh transactions across network and disk awaits"
    )]
    async fn refresh_catalog(
        &self,
        http_client_factory: &HttpClientFactory,
        reason: RefreshReason<'_>,
    ) -> CoreResult<CatalogScope> {
        if let RefreshReason::Deadline(margin) = reason
            && let Some(scope) = self.fresh_scope(margin).await
        {
            return Ok(scope);
        }
        let mut gate = self.refresh_gate.lock().await;
        match reason {
            RefreshReason::Deadline(margin) => {
                if let Some(scope) = self.fresh_scope(margin).await {
                    return Ok(scope);
                }
            }
            RefreshReason::Hint(batch) => {
                let state = self.state.read().await;
                if !self.scope_matches(&state, &batch.scope)
                    || !batch.hints.iter().any(|hint| hint.needs_refresh(&state))
                {
                    return Ok(state.scope());
                }
            }
        }
        // This refresh must observe the previous one's cache write, not
        // conflict with it.
        self.settle_catalog_persistence(&mut gate).await;

        self.endpoint_client.prepare_auth().await?;
        let (scope, mut current_etag) = self
            .current_snapshot(|state| (state.scope(), state.etag.clone()))
            .await;
        if let RefreshReason::Hint(hint) = reason
            && hint.scope != scope
        {
            return Err(catalog_scope_changed());
        }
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
                            if let RefreshReason::Deadline(margin) = reason
                                && fresh_until.is_some_and(|until| {
                                    Instant::now() + margin * 2 < until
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
            && let Some(error) =
                failure.replay(&scope, current_etag.as_deref(), http_client_factory)
        {
            return Err(error);
        }

        let result = async {
            let fetched = self
                .endpoint_client
                .list_models_for_identity(
                    &client_version,
                    http_client_factory.clone(),
                    current_etag.as_deref(),
                    &scope.identity,
                )
                .await?;
            match fetched {
                ModelsFetchResult::Modified { models, etag } => {
                    validate_catalog_capabilities(&models).map_err(CodexErr::InvalidRequest)?;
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
                if let RefreshReason::Hint(batch) = reason {
                    let mut state = self.state.write().await;
                    if self.scope_matches(&state, &scope) {
                        // A 304 or untagged replacement can leave hints unresolved.
                        // Remember the last mismatch for each validator separately.
                        for hint in &batch.hints {
                            if hint.needs_refresh(&state) {
                                state.checked_hints.insert(hint.slug.clone(), hint.etag.clone());
                            }
                        }
                    }
                }
                self.with_fresh_snapshot(&scope, |_| ()).await?;
                Ok(scope)
            }
            Err(error) => {
                if !self.scope_is_current(&scope).await {
                    return Err(catalog_scope_changed());
                }
                gate.last_failure = Some(ModelsRefreshFailure::new(
                    scope,
                    current_etag,
                    http_client_factory,
                    &error,
                ));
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
        match self.cache_manager
            .persist_cache_for_identity_outcome(models, etag, version, &scope.identity, write_basis)
            .await
        {
            CacheWriteOutcome::Written(write) => Some(write),
            CacheWriteOutcome::RevisionConflict => {
                self.mark_memory_unconfirmed(scope).await;
                None
            }
            CacheWriteOutcome::IdentityChanged | CacheWriteOutcome::IoFailure => None,
        }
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
