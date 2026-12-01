mod auth;
mod catalog;
mod error;
mod mantle;
mod runtime;
mod runtime_catalog;

use std::path::PathBuf;
use std::sync::Arc;

use codex_api::ApiError;
use codex_api::Provider;
use codex_api::SharedAuthProvider;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::auth::BedrockApiKeyAuth;
use codex_model_provider_info::ModelProviderAwsAuthInfo;
use codex_model_provider_info::ModelProviderInfo;
use codex_models_manager::manager::SharedModelsManager;
use codex_models_manager::manager::StaticModelsManager;
use codex_protocol::account::AmazonBedrockCredentialSource;
use codex_protocol::account::ProviderAccount;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelsResponse;

use crate::auth::ProviderAuthScope;
use crate::auth::ResolvedProviderAuth;
use crate::provider::ModelProvider;
use crate::provider::ModelProviderFuture;
use crate::provider::ProviderAccountResult;
use crate::provider::ProviderAccountState;
use crate::provider::ProviderCapabilities;
use crate::provider::ResolvedModelProviderClientSetup;
pub(crate) use catalog::static_model_catalog;
use catalog::with_supported_service_tiers;
use runtime_catalog::static_runtime_model_catalog;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BedrockEndpoint {
    Mantle,
    Runtime,
}

/// Runtime provider for Amazon Bedrock's OpenAI-compatible endpoints.
#[derive(Clone, Debug)]
pub(crate) struct AmazonBedrockModelProvider {
    pub(crate) info: ModelProviderInfo,
    pub(crate) aws: ModelProviderAwsAuthInfo,
    endpoint: BedrockEndpoint,
    auth_manager: Option<Arc<AuthManager>>,
    // Scoped to this provider's immutable AWS configuration; clones share initialization.
    sdk_context: Arc<tokio::sync::OnceCell<codex_aws_auth::AwsAuthContext>>,
}

impl AmazonBedrockModelProvider {
    pub(crate) fn new(
        provider_info: ModelProviderInfo,
        auth_manager: Option<Arc<AuthManager>>,
    ) -> Self {
        let endpoint = if provider_info.is_amazon_bedrock_runtime() {
            BedrockEndpoint::Runtime
        } else {
            BedrockEndpoint::Mantle
        };
        let aws = provider_info
            .aws
            .clone()
            .unwrap_or(ModelProviderAwsAuthInfo {
                profile: None,
                region: None,
            });
        Self {
            info: provider_info,
            aws,
            endpoint,
            auth_manager,
            sdk_context: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    fn managed_auth(&self) -> Option<BedrockApiKeyAuth> {
        self.auth_manager
            .as_ref()
            .and_then(|auth_manager| auth_manager.auth_cached())
            .and_then(|auth| match auth {
                CodexAuth::BedrockApiKey(auth) => Some(auth),
                CodexAuth::ApiKey(_)
                | CodexAuth::Chatgpt(_)
                | CodexAuth::ChatgptAuthTokens(_)
                | CodexAuth::Headers(_)
                | CodexAuth::AgentIdentity(_)
                | CodexAuth::PersonalAccessToken(_) => None,
            })
    }

    async fn auth(&self) -> Option<CodexAuth> {
        self.managed_auth().map(CodexAuth::BedrockApiKey)
    }

    async fn api_provider(&self) -> Result<Provider> {
        let mut api_provider_info = self.info.clone();
        api_provider_info.base_url = self.runtime_base_url().await?;
        api_provider_info.to_api_provider(/*auth_mode*/ None)
    }

    fn base_url_for_region(&self, region: &str) -> Result<String> {
        match self.endpoint {
            BedrockEndpoint::Mantle => mantle::base_url(region),
            BedrockEndpoint::Runtime => Ok(runtime::base_url(region)),
        }
    }

    async fn runtime_base_url(&self) -> Result<Option<String>> {
        let managed_auth = self.managed_auth();
        let method = self.resolve_auth_method(managed_auth.as_ref()).await?;
        self.base_url_for_region(method.region()).map(Some)
    }

    async fn api_setup(
        &self,
        managed_auth: Option<&BedrockApiKeyAuth>,
    ) -> Result<(Provider, SharedAuthProvider)> {
        let method = self.resolve_auth_method(managed_auth).await?;
        let mut info = self.info.clone();
        info.base_url = Some(self.base_url_for_region(method.region())?);
        Ok((
            info.to_api_provider(None)?,
            method.into_provider(self.endpoint),
        ))
    }

    async fn api_auth(&self) -> Result<SharedAuthProvider> {
        let managed_auth = self.managed_auth();
        Ok(self
            .resolve_auth_method(managed_auth.as_ref())
            .await?
            .into_provider(self.endpoint))
    }

    async fn resolve_auth_method(
        &self,
        managed_auth: Option<&BedrockApiKeyAuth>,
    ) -> Result<auth::BedrockAuthMethod> {
        auth::resolve_auth_method(managed_auth, &self.aws, self.endpoint, &self.sdk_context).await
    }

    fn known_region(&self) -> Option<String> {
        auth::known_region(self.managed_auth().as_ref(), &self.aws, &self.sdk_context)
    }
}

impl ModelProvider for AmazonBedrockModelProvider {
    fn info(&self) -> &ModelProviderInfo {
        &self.info
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            namespace_tools: true,
            image_generation: false,
            web_search: self.endpoint == BedrockEndpoint::Mantle,
        }
    }

    fn supports_hosted_web_search(&self, model: &str) -> bool {
        self.endpoint == BedrockEndpoint::Mantle
            && self.known_region().is_some_and(|region| {
                // AWS Web Search regional/model support, verified 2026-10-26:
                // https://docs.aws.amazon.com/bedrock/latest/userguide/web-search.html
                match region.as_str() {
                    "us-east-1" | "us-east-2" | "us-west-2" => matches!(model,
                        codex_model_provider_info::AMAZON_BEDROCK_GPT_6_ASTRA_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_6_SOL_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_6_LUNA_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_SOL_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_5_5_MODEL_ID
                        | "openai.gpt-5.4"),
                    "us-gov-west-1" => matches!(model,
                        codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID
                        | codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID
                        | "openai.gpt-5.4"),
                    _ => false,
                }
            })
    }

    fn hosted_web_search_requires_cached_access(&self) -> bool {
        true
    }

    fn prepare_hosted_web_search(&self) -> ModelProviderFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.endpoint == BedrockEndpoint::Mantle {
                let managed_auth = self.managed_auth();
                // Reuse request auth's cancellation-safe OnceCell; do not build
                // a second AWS region/profile loader for tool planning.
                self.resolve_auth_method(managed_auth.as_ref()).await?;
            }
            Ok(())
        })
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.managed_auth()
            .and_then(|_| self.auth_manager.as_ref().cloned())
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        Box::pin(AmazonBedrockModelProvider::auth(self))
    }

    fn account_state(&self) -> ProviderAccountResult {
        let credential_source = if self.managed_auth().is_some() {
            AmazonBedrockCredentialSource::CodexManaged
        } else {
            AmazonBedrockCredentialSource::AwsManaged
        };
        Ok(ProviderAccountState {
            account: Some(ProviderAccount::AmazonBedrock { credential_source }),
            requires_openai_auth: false,
        })
    }

    fn map_api_error(&self, error: ApiError) -> CodexErr {
        error::map_api_error(error)
    }

    fn api_provider(&self) -> ModelProviderFuture<'_, Result<Provider>> {
        Box::pin(AmazonBedrockModelProvider::api_provider(self))
    }

    fn runtime_base_url(&self) -> ModelProviderFuture<'_, Result<Option<String>>> {
        Box::pin(AmazonBedrockModelProvider::runtime_base_url(self))
    }

    fn api_auth(&self) -> ModelProviderFuture<'_, Result<SharedAuthProvider>> {
        Box::pin(AmazonBedrockModelProvider::api_auth(self))
    }

    fn resolve_unscoped_client_setup(
        &self,
    ) -> ModelProviderFuture<'_, Result<(Provider, SharedAuthProvider)>> {
        Box::pin(async move {
            let managed_auth = self.managed_auth();
            self.api_setup(managed_auth.as_ref()).await
        })
    }

    fn resolve_client_setup(
        &self,
        _scope: ProviderAuthScope,
    ) -> ModelProviderFuture<'_, Result<ResolvedModelProviderClientSetup>> {
        Box::pin(async move {
            let managed_auth = self.managed_auth();
            let (api_provider, auth) = self.api_setup(managed_auth.as_ref()).await?;
            Ok(ResolvedModelProviderClientSetup {
                auth: managed_auth.map(CodexAuth::BedrockApiKey),
                api_provider,
                resolved_auth: ResolvedProviderAuth::new(auth),
            })
        })
    }

    fn models_manager(
        &self,
        _model_provider_id: &str,
        _codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        let manager = match config_model_catalog {
            Some(catalog) => StaticModelsManager::new(None, with_supported_service_tiers(catalog)),
            None => StaticModelsManager::new(
                None,
                match self.endpoint {
                    BedrockEndpoint::Mantle => static_model_catalog(),
                    BedrockEndpoint::Runtime => static_runtime_model_catalog(),
                },
            )
            .requiring_explicit_selection(),
        };
        Arc::new(manager)
    }
}



