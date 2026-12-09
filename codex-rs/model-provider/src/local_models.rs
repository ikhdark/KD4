use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use codex_http_client::HttpClientFactory;
use codex_http_client::with_dispatch_guard;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::ProviderKind;
use codex_model_provider_info::local::model_list_url;
use codex_model_provider_info::local::MAX_LOCAL_CATALOG_BYTES;
use codex_model_provider_info::local::MAX_LOCAL_CATALOG_MODELS;
use codex_model_provider_info::local::parse_model_ids;
use codex_models_manager::manager::ModelsCacheIdentity;
use codex_models_manager::manager::ModelsEndpointClient;
use codex_models_manager::manager::ModelsEndpointFuture;
use codex_models_manager::manager::ModelsFetchResult;
use codex_models_manager::manager::OpenAiModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CoreResult;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelVisibility;
use url::Url;

use crate::auth::provider_cache_auth_identity;
use crate::auth::provider_cache_auth_identity_for_auth;
use crate::auth::resolve_catalog_provider_auth;
use crate::provider::ModelProviderCacheIdentity;
use crate::provider::request_api_provider;

struct LocalModelsEndpoint {
    provider_id: String,
    info: ModelProviderInfo,
    home: PathBuf,
    auth_manager: Option<Arc<AuthManager>>,
    cache_identity: ModelProviderCacheIdentity,
    pool: Mutex<Option<(HttpClientFactory, codex_http_client::RouteAwareClientPool)>>,
}

impl fmt::Debug for LocalModelsEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalModelsEndpoint")
            .finish_non_exhaustive()
    }
}

impl LocalModelsEndpoint {
    fn pool_for(&self, factory: HttpClientFactory) -> codex_http_client::RouteAwareClientPool {
        let mut cached = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((previous, pool)) = cached.as_ref()
            && previous == &factory
        {
            return pool.clone();
        }
        let pool = codex_http_client::RouteAwareClientPool::new(
            factory.clone(),
            codex_http_client::ClientRouteClass::Other,
        );
        *cached = Some((factory, pool.clone()));
        pool
    }
}

// Readiness already owns discovery. Hand off its discovered result without
// blocking startup on optional storage. No lock is held across I/O or awaits.
struct ReadinessCatalog {
    provider_id: String,
    info: ModelProviderInfo,
    home: PathBuf,
    ids: Vec<String>,
    observed_after: Instant,
    expires: Instant,
}

impl ReadinessCatalog {
    fn matches(&self, provider_id: &str, info: &ModelProviderInfo, home: &std::path::Path) -> bool {
        self.provider_id == provider_id && &self.info == info && self.home == home
    }
}

// Readiness runs before provider request authentication is available. Only
// seed catalogs whose discovery uses the same request settings.
fn can_use_readiness_catalog(info: &ModelProviderInfo) -> bool {
    !info.requires_openai_auth
        && info.auth.is_none()
        && info.env_key.is_none()
        && info.experimental_bearer_token.is_none()
        && info
            .http_headers
            .as_ref()
            .is_none_or(|headers| headers.is_empty())
        && info
            .env_http_headers
            .as_ref()
            .is_none_or(|headers| headers.is_empty())
        && info
            .query_params
            .as_ref()
            .is_none_or(|query| query.is_empty())
}

fn readiness_catalogs() -> &'static Mutex<Vec<ReadinessCatalog>> {
    static CATALOGS: OnceLock<Mutex<Vec<ReadinessCatalog>>> = OnceLock::new();
    CATALOGS.get_or_init(Mutex::default)
}

fn descriptors(ids: Vec<String>) -> Vec<ModelInfo> {
    ids.into_iter().map(|id| {
        let mut info = codex_models_manager::model_info::model_info_from_slug(&id);
        info.model_messages = None;
        info.visibility = ModelVisibility::List;
        info.description = Some("Installed local model; capabilities are unknown unless configured in model_catalog_json.".into());
        info.context_window = None;
        info.input_modalities = vec![InputModality::Text];
        info
    }).collect()
}

impl LocalModelsEndpoint {
    async fn discover(
        &self,
        factory: HttpClientFactory,
        expected_identity: Option<&str>,
    ) -> CoreResult<Vec<ModelInfo>> {
        let base = self
            .info
            .base_url
            .as_deref()
            .ok_or_else(|| std::io::Error::other("local provider has no base URL"))?;
        let url = model_list_url(self.info.kind, base)?;
        // Provider-command authentication has its own deadline. Keep it outside
        // the existing network and response-body budget.
        let (auth, api_auth) = resolve_catalog_provider_auth(
            &self.info,
            self.auth_manager.as_ref(),
            expected_identity.is_some(),
        )
        .await?;
        let api_provider =
            request_api_provider(&self.info, auth.as_ref().map(CodexAuth::auth_mode))?;
        let mut headers = api_provider.headers;
        api_auth
            .try_add_auth_headers(&mut headers)
            .map_err(std::io::Error::other)?;
        if expected_identity.is_some_and(|expected| {
            expected
                != self.cache_identity.for_auth_identity(
                    &self.info,
                    provider_cache_auth_identity_for_auth(
                        auth.as_ref(),
                        self.auth_manager.as_deref(),
                    ),
                )
        }) {
            return Err(CodexErr::InvalidRequest(
                "local catalog authentication changed before dispatch".into(),
            ));
        }

        let mut url = Url::parse(&url).map_err(std::io::Error::other)?;
        if let Some(query) = api_provider.query_params
            && !query.is_empty()
        {
            url.query_pairs_mut().extend_pairs(query);
        }
        // Managed and configured headers (including arbitrary vendor auth
        // headers) and query parameters are for this catalog origin only.
        let origin = (!headers.is_empty()
            || url.query().is_some()
            || !url.username().is_empty()
            || url.password().is_some())
        .then(|| url.origin());
        let guard = api_auth.dispatch_guard();
        let started = Instant::now();
        let ids = tokio::time::timeout(Duration::from_secs(10), async {
            let pool = self.pool_for(factory);
            let mut request = pool.get(url).headers(headers);
            if let Some(origin) = origin {
                request = request.redirect_filter(move |target| target.origin() == origin);
            }
            let mut response = with_dispatch_guard(guard, request.send())
                .await
                .map_err(std::io::Error::other)?;
            if !response.status().is_success() {
                return Err(std::io::Error::other(format!(
                    "failed to list local models: HTTP {}",
                    response.status()
                )));
            }
            let too_large = || {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("local models response exceeds {MAX_LOCAL_CATALOG_BYTES} bytes"),
                )
            };
            if response
                .content_length()
                .is_some_and(|size| size > MAX_LOCAL_CATALOG_BYTES as u64)
            {
                return Err(too_large());
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(std::io::Error::other)? {
                if chunk.len() > MAX_LOCAL_CATALOG_BYTES - bytes.len() {
                    return Err(too_large());
                }
                bytes.extend_from_slice(&chunk);
            }
            let value = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            let ids = parse_model_ids(self.info.kind, &value)?;
            if ids.len() > MAX_LOCAL_CATALOG_MODELS {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("local models response exceeds {MAX_LOCAL_CATALOG_MODELS} models"),
                ));
            }
            Ok(ids)
        })
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "local catalog discovery timed out",
            )
        })??;

        if self.auth_manager.is_none() && can_use_readiness_catalog(&self.info) {
            let mut entries = readiness_catalogs()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = entries.iter_mut().find(|entry| {
                entry.matches(&self.provider_id, &self.info, &self.home)
                    && entry.observed_after <= started
                    && Instant::now() < entry.expires
            }) {
                // Replace an older handoff without extending its original
                // lifetime or overwriting discovery started after ours.
                entry.ids.clone_from(&ids);
                entry.observed_after = started;
            }
        }
        Ok(descriptors(ids))
    }
}

impl ModelsEndpointClient for LocalModelsEndpoint {
    fn has_authoritative_catalog(&self) -> bool {
        true
    }
    fn has_command_auth(&self) -> bool {
        self.info.has_command_auth()
    }
    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn list_models<'a>(
        &'a self,
        _version: &'a str,
        factory: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<(Vec<ModelInfo>, Option<String>)>> {
        Box::pin(async move { Ok((self.discover(factory, None).await?, None)) })
    }
    fn list_models_for_identity<'a>(
        &'a self,
        _version: &'a str,
        factory: HttpClientFactory,
        _etag: Option<&'a str>,
        expected_identity: &'a str,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsFetchResult>> {
        Box::pin(async move {
            Ok(ModelsFetchResult::Modified {
                models: self.discover(factory, Some(expected_identity)).await?,
                etag: None,
            })
        })
    }
}

pub(crate) fn manager(
    provider_id: &str,
    info: ModelProviderInfo,
    home: PathBuf,
    auth_manager: Option<Arc<AuthManager>>,
) -> OpenAiModelsManager {
    let seed = if auth_manager.is_none() && can_use_readiness_catalog(&info) {
        let now = Instant::now();
        readiness_catalogs()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|entry| entry.matches(provider_id, &info, &home) && now < entry.expires)
            .map(|entry| {
                (
                    entry.ids.clone(),
                    entry.expires.saturating_duration_since(now),
                )
            })
    } else {
        None
    };
    let command_auth_manager = auth_manager.clone().filter(|_| info.has_command_auth());
    let endpoint = Arc::new(LocalModelsEndpoint {
        provider_id: provider_id.to_owned(),
        cache_identity: ModelProviderCacheIdentity::new(provider_id, &info),
        info,
        home: home.clone(),
        auth_manager,
        pool: Mutex::new(None),
    });
    let identity: ModelsCacheIdentity = {
        let endpoint = Arc::clone(&endpoint);
        Arc::new(move || {
            endpoint.cache_identity.for_auth_identity(
                &endpoint.info,
                provider_cache_auth_identity(endpoint.auth_manager.as_deref()),
            )
        })
    };
    let manager = OpenAiModelsManager::new(home, endpoint, command_auth_manager, identity);
    if let Some((ids, remaining)) = seed {
        manager.with_discovered_catalog(descriptors(ids), remaining)
    } else {
        manager
    }
}

/// Hand readiness discovery to catalog consumers, bounded to eight endpoint scopes.
pub async fn store_discovered_local_models(
    provider_id: &str,
    info: &ModelProviderInfo,
    home: PathBuf,
    ids: Vec<String>,
) {
    if ids.len() > MAX_LOCAL_CATALOG_MODELS
        || ids
            .iter()
            .try_fold(0usize, |len, id| len.checked_add(id.len()))
            .is_none_or(|len| len > MAX_LOCAL_CATALOG_BYTES)
        || !matches!(info.kind, ProviderKind::Ollama | ProviderKind::LmStudio)
        || !can_use_readiness_catalog(info)
    {
        return;
    }
    let mut entries = readiness_catalogs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    entries.retain(|entry| now < entry.expires && !entry.matches(provider_id, info, &home));
    if entries.len() == 8 {
        entries.remove(0);
    }
    entries.push(ReadinessCatalog {
        provider_id: provider_id.into(),
        info: info.clone(),
        home,
        ids,
        observed_after: now,
        expires: now + Duration::from_secs(300),
    });
}
