use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_api::AllowedCaller;
use codex_api::ApproximateLocation;
use codex_api::ExternalWebAccess;
use codex_api::ExternalWebAccessMode;
use codex_api::LocationType;
use codex_api::SearchContextSize;
use codex_api::SearchFilters;
use codex_api::SearchSettings;
use codex_runtime_config::Config;
use codex_extension_api::ConfigContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ToolContributor;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::config_types::WebSearchContextSize;
use codex_protocol::config_types::WebSearchMode;

use crate::tool::WebSearchTool;

#[derive(Clone)]
struct WebSearchExtension {
    auth_manager: Arc<AuthManager>,
}

#[derive(Clone, PartialEq)]
struct WebSearchSettings {
    available: bool,
    provider: ModelProviderInfo,
    request_settings: SearchSettings,
    http_client_factory: HttpClientFactory,
}

impl From<&Config> for WebSearchSettings {
    fn from(config: &Config) -> Self {
        let web_search_mode = config.web_search_mode.value();
        Self {
            // Core selects this executor per turn using the model's search transport.
            available: (config.model_provider.is_openai()
                || config.model_provider.uses_openai_actor_authorization())
                && web_search_mode != WebSearchMode::Disabled,
            provider: config.model_provider.clone(),
            request_settings: search_settings(config, web_search_mode),
            http_client_factory: config.http_client_factory(),
        }
    }
}

struct WebSearchExtensionConfig {
    settings: WebSearchSettings,
    http_clients: RouteAwareClientPool,
    mutable_tls_roots: bool,
}

#[derive(Default)]
struct WebSearchThreadState(Mutex<Option<Arc<WebSearchExtensionConfig>>>);

impl WebSearchThreadState {
    fn refresh(thread_store: &ExtensionData, previous_config: Option<&Config>, config: &Config) {
        let settings = WebSearchSettings::from(config);
        let settings_changed =
            previous_config.is_none_or(|previous| settings != WebSearchSettings::from(previous));
        let mutable_tls_roots = ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE", "SSL_CERT_DIR"]
            .into_iter()
            .any(|name| std::env::var_os(name).is_some());
        let state = thread_store.get_or_init(Self::default);
        let mut current = state.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (settings, reused_pool) = if let Some(previous) = current.as_ref() {
            // Unrelated callbacks can run after a newer web config was already published.
            let same_settings = !settings_changed || previous.settings == settings;
            let settings = if same_settings { &previous.settings } else { &settings };
            // Keep caches scoped to the effective provider and transport. An
            // existing client retains its TLS roots, so process trust overrides
            // still trigger refreshes, including in-place certificate rotation.
            let reuse = !previous.mutable_tls_roots
                && !mutable_tls_roots
                && previous.settings.provider == settings.provider
                && previous.settings.http_client_factory == settings.http_client_factory;
            if same_settings && reuse {
                return;
            }
            (
                settings.clone(),
                reuse.then(|| previous.http_clients.clone()),
            )
        } else {
            (settings, None)
        };
        let http_clients = reused_pool.unwrap_or_else(|| {
            RouteAwareClientPool::new(settings.http_client_factory.clone(), ClientRouteClass::Api)
        });
        *current = Some(Arc::new(WebSearchExtensionConfig {
            settings,
            http_clients,
            mutable_tls_roots,
        }));
    }

    fn snapshot(thread_store: &ExtensionData) -> Option<Arc<WebSearchExtensionConfig>> {
        let state = thread_store.get::<Self>()?;
        let config = state.0.lock().unwrap_or_else(PoisonError::into_inner).clone();
        config
    }
}

fn search_settings(config: &Config, web_search_mode: WebSearchMode) -> SearchSettings {
    let web_search_config = config.web_search_config.as_ref();
    SearchSettings {
        user_location: web_search_config
            .and_then(|config| config.user_location.as_ref())
            .map(|location| ApproximateLocation {
                r#type: LocationType::Approximate,
                country: location.country.clone(),
                region: location.region.clone(),
                city: location.city.clone(),
                timezone: location.timezone.clone(),
            }),
        search_context_size: web_search_config
            .and_then(|config| config.search_context_size)
            .map(|size| match size {
                WebSearchContextSize::Low => SearchContextSize::Low,
                WebSearchContextSize::Medium => SearchContextSize::Medium,
                WebSearchContextSize::High => SearchContextSize::High,
            }),
        filters: web_search_config
            .and_then(|config| config.filters.as_ref())
            .map(|filters| SearchFilters {
                allowed_domains: filters.allowed_domains.clone(),
                blocked_domains: None,
            }),
        allowed_callers: Some(vec![AllowedCaller::Direct]),
        external_web_access: Some(external_web_access_for_mode(web_search_mode)),
        ..Default::default()
    }
}

fn external_web_access_for_mode(web_search_mode: WebSearchMode) -> ExternalWebAccess {
    match web_search_mode {
        WebSearchMode::Disabled | WebSearchMode::Cached => ExternalWebAccess::Boolean(false),
        WebSearchMode::Indexed => ExternalWebAccess::Mode(ExternalWebAccessMode::Indexed),
        WebSearchMode::Live => ExternalWebAccess::Boolean(true),
    }
}

impl ThreadLifecycleContributor<Config> for WebSearchExtension {
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            WebSearchThreadState::refresh(input.thread_store, None, input.config);
        })
    }
}

impl ConfigContributor<Config> for WebSearchExtension {
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        previous_config: &Config,
        new_config: &Config,
    ) {
        WebSearchThreadState::refresh(thread_store, Some(previous_config), new_config);
    }
}

impl ToolContributor for WebSearchExtension {
    fn tools(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> Vec<Arc<dyn codex_extension_api::ToolExecutor<codex_extension_api::ToolCall>>> {
        let Some(config) = WebSearchThreadState::snapshot(thread_store) else {
            return Vec::new();
        };
        if !config.settings.available {
            return Vec::new();
        }

        vec![Arc::new(WebSearchTool {
            session_id: session_store.level_id().to_string(),
            provider: create_model_provider(
                config.settings.provider.clone(),
                Some(self.auth_manager.clone()),
            ),
            settings: config.settings.request_settings.clone(),
            http_clients: config.http_clients.clone(),
        })]
    }
}

pub fn install(registry: &mut ExtensionRegistryBuilder<Config>, auth_manager: Arc<AuthManager>) {
    let extension = Arc::new(WebSearchExtension { auth_manager });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.tool_contributor(extension);
}
