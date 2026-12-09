use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_api::ApproximateLocation;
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
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_protocol::config_types::WebSearchContextSize;

use crate::tool::WebSearchTool;

#[derive(Clone)]
struct WebSearchExtension {
    provider: SharedModelProvider,
}

#[derive(Clone, PartialEq)]
struct WebSearchSettings {
    request_settings: SearchSettings,
    http_client_factory: HttpClientFactory,
}

impl From<&Config> for WebSearchSettings {
    fn from(config: &Config) -> Self {
        Self {
            request_settings: search_settings(config),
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
            // An existing client retains its TLS roots, so process trust overrides
            // still trigger refreshes, including in-place certificate rotation.
            let reuse = !previous.mutable_tls_roots
                && !mutable_tls_roots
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

fn search_settings(config: &Config) -> SearchSettings {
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

        vec![Arc::new(WebSearchTool {
            session_id: session_store.level_id().to_string(),
            provider: Arc::clone(&self.provider),
            settings: config.settings.request_settings.clone(),
            http_clients: config.http_clients.clone(),
        })]
    }
}

pub fn install(registry: &mut ExtensionRegistryBuilder<Config>, auth_manager: Arc<AuthManager>) {
    let extension = Arc::new(WebSearchExtension {
        provider: create_model_provider(Some(auth_manager)),
    });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.tool_contributor(extension);
}
