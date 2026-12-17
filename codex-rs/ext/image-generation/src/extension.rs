use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_extension_api::ConfigContributor;
use codex_extension_api::ContextContributor;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::PromptFragment;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolContributor;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolSurfaceSnapshot;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_runtime_config::Config;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::backend::CodexImagesBackend;
use crate::tool::ImageGenerationTool;

#[derive(Clone)]
struct ImageGenerationExtension {
    provider: SharedModelProvider,
    resolve_save_root: Arc<SaveRootResolver>,
}

type SaveRootResolver = dyn Fn(&Config) -> Option<AbsolutePathBuf> + Send + Sync;

#[derive(Clone, PartialEq)]
struct ImageGenerationSettings {
    workflow_assets: Option<std::path::PathBuf>,
    save_root: Option<AbsolutePathBuf>,
    http_client_factory: HttpClientFactory,
}

impl ImageGenerationSettings {
    fn from_config(config: &Config, resolve_save_root: &SaveRootResolver) -> Self {
        Self {
            workflow_assets: config.image_workflow_assets(),
            save_root: resolve_save_root(config),
            http_client_factory: config.http_client_factory(),
        }
    }

    fn matches(&self, config: &Config, resolve_save_root: &SaveRootResolver) -> bool {
        self.http_client_factory == config.http_client_factory()
            && self.workflow_assets == config.image_workflow_assets()
            && self.save_root == resolve_save_root(config)
    }
}

struct ImageGenerationExtensionConfig {
    revision: u64,
    settings: ImageGenerationSettings,
    http_clients: RouteAwareClientPool,
    mutable_tls_roots: bool,
}

#[derive(Default)]
struct ImageGenerationThreadState {
    config: Mutex<Option<Arc<ImageGenerationExtensionConfig>>>,
}

impl ImageGenerationThreadState {
    fn snapshot(thread_store: &ExtensionData) -> Option<Arc<ImageGenerationExtensionConfig>> {
        let state = thread_store.get::<Self>()?;
        state
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn refresh(
        &self,
        settings: ImageGenerationSettings,
        image_settings_changed: bool,
        mutable_tls_roots: bool,
    ) {
        let mut current = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        let config = if let Some(previous) = current.as_ref() {
            // A callback for an unrelated edit can arrive after a newer image setting.
            // Keep the published settings rather than restoring that callback's older view.
            let same_settings = !image_settings_changed || previous.settings == settings;
            // A transport retains its TLS roots. Preserve config-triggered refreshes for
            // mutable process trust overrides, including rotation at an unchanged path.
            let reuse_pool = !previous.mutable_tls_roots
                && !mutable_tls_roots
                && (same_settings
                    || previous.settings.http_client_factory == settings.http_client_factory);
            if same_settings && reuse_pool {
                return;
            }
            let settings = if same_settings {
                previous.settings.clone()
            } else {
                settings
            };
            let surface_changed = previous.settings.save_root != settings.save_root || !reuse_pool;
            ImageGenerationExtensionConfig {
                revision: previous.revision.wrapping_add(u64::from(surface_changed)),
                http_clients: if reuse_pool {
                    previous.http_clients.clone()
                } else {
                    image_generation_http_clients(settings.http_client_factory.clone())
                },
                settings,
                mutable_tls_roots,
            }
        } else {
            ImageGenerationExtensionConfig {
                revision: 1,
                http_clients: image_generation_http_clients(settings.http_client_factory.clone()),
                settings,
                mutable_tls_roots,
            }
        };
        *current = Some(Arc::new(config));
    }
}

impl ImageGenerationExtension {
    fn refresh_config(
        &self,
        thread_store: &ExtensionData,
        previous_config: Option<&Config>,
        new_config: &Config,
    ) {
        let resolver = self.resolve_save_root.as_ref();
        let settings = ImageGenerationSettings::from_config(new_config, resolver);
        let image_settings_changed =
            previous_config.is_none_or(|previous| !settings.matches(previous, resolver));
        let mutable_tls_roots = ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE", "SSL_CERT_DIR"]
            .into_iter()
            .any(|name| std::env::var_os(name).is_some());
        thread_store
            .get_or_init(ImageGenerationThreadState::default)
            .refresh(settings, image_settings_changed, mutable_tls_roots);
    }

    fn tools_for_config(
        &self,
        config: &ImageGenerationExtensionConfig,
        thread_id: &str,
    ) -> Vec<Arc<dyn ToolExecutor<ToolCall>>> {
        vec![Arc::new(ImageGenerationTool::new(
            CodexImagesBackend::new(
                Arc::clone(&self.provider),
                config.http_clients.clone(),
            ),
            config.settings.save_root.clone(),
            thread_id.to_owned(),
        ))]
    }
}

fn image_generation_http_clients(http_client_factory: HttpClientFactory) -> RouteAwareClientPool {
    RouteAwareClientPool::with_connect_timeout(
        http_client_factory,
        ClientRouteClass::Api,
        Duration::from_secs(30),
    )
}

impl ThreadLifecycleContributor<Config> for ImageGenerationExtension {
    /// Seeds image-generation configuration when a thread begins.
    fn on_thread_start<'a>(
        &'a self,
        input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            self.refresh_config(input.thread_store, None, input.config);
        })
    }
}

impl ConfigContributor<Config> for ImageGenerationExtension {
    /// Refreshes image-generation configuration after thread configuration changes.
    fn on_config_changed(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
        previous_config: &Config,
        new_config: &Config,
    ) {
        self.refresh_config(thread_store, Some(previous_config), new_config);
    }
}

impl ContextContributor for ImageGenerationExtension {
    fn contribute_thread_context<'a>(
        &'a self,
        _session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<PromptFragment>> {
        Box::pin(async move {
            let Some(config) = ImageGenerationThreadState::snapshot(thread_store) else {
                return Vec::new();
            };
            if config.settings.workflow_assets.is_none() {
                return Vec::new();
            }
            // The CLI route must be discoverable even when the native tool is not exposed.
            vec![PromptFragment::developer_capability(format!(
                "Before image work, read and follow the complete raster workflow via `read_file(path=\"{}\")`. Use the built-in image tool by default; CLI only on explicit request or informed fallback consent. Never ask for secrets in chat.",
                codex_conversation::context::IMAGE_WORKFLOW_LOCATOR
            ))]
        })
    }
}

impl ToolContributor for ImageGenerationExtension {
    fn surface_revision(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> u64 {
        ImageGenerationThreadState::snapshot(thread_store).map_or(0, |config| config.revision)
    }

    fn surface_snapshot(
        &self,
        _session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> ToolSurfaceSnapshot {
        let Some(config) = ImageGenerationThreadState::snapshot(thread_store) else {
            return ToolSurfaceSnapshot {
                revision: 0,
                tools: Vec::new(),
            };
        };
        ToolSurfaceSnapshot {
            revision: config.revision,
            tools: self.tools_for_config(&config, thread_store.level_id()),
        }
    }

    fn tools(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> Vec<Arc<dyn ToolExecutor<ToolCall>>> {
        self.surface_snapshot(session_store, thread_store).tools
    }
}

/// Installs the standalone image-generation extension contributors.
pub fn install(
    registry: &mut ExtensionRegistryBuilder<Config>,
    auth_manager: Arc<AuthManager>,
    resolve_save_root: impl Fn(&Config) -> Option<AbsolutePathBuf> + Send + Sync + 'static,
) {
    let extension = Arc::new(ImageGenerationExtension {
        provider: create_model_provider(Some(auth_manager)),
        resolve_save_root: Arc::new(resolve_save_root),
    });
    registry.thread_lifecycle_contributor(extension.clone());
    registry.config_contributor(extension.clone());
    registry.prompt_contributor(extension.clone());
    registry.tool_contributor(extension);
}
