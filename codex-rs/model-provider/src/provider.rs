use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use codex_api::Provider;
use codex_api::SharedAuthProvider;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_models_manager::manager::ModelsCacheIdentity;
use codex_models_manager::manager::OpenAiModelsManager;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::account::ProviderAccount;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;

use crate::auth::ResolvedProviderAuth;
use crate::auth::resolve_provider_auth_for_scope;
use crate::auth::resolve_unscoped_provider_auth;
use crate::models_endpoint::OpenAiModelsEndpoint;

/// The fixed endpoint and credentials resolved for a specific model request.
pub struct ResolvedModelProviderClientSetup {
    pub auth: Option<CodexAuth>,
    pub api_provider: Provider,
    pub resolved_auth: ResolvedProviderAuth,
}

/// Error returned when the Codex account cannot be projected to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAccountError {
    CredentialsUnavailable(std::io::ErrorKind),
    AuthFileTooLarge(codex_login::AuthFileSizeError),
    MissingChatgptAccountDetails,
}

impl fmt::Display for ProviderAccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CredentialsUnavailable(kind) => write!(
                f,
                "credentials unavailable ({kind:?}); reload authentication to retry"
            ),
            Self::AuthFileTooLarge(error) => fmt::Display::fmt(error, f),
            Self::MissingChatgptAccountDetails => {
                write!(f, "plan type is required for chatgpt authentication")
            }
        }
    }
}

impl std::error::Error for ProviderAccountError {}

pub type ProviderAccountResult = std::result::Result<Option<ProviderAccount>, ProviderAccountError>;

/// Request and account authority for the ChatGPT Codex Responses service.
#[derive(Debug)]
pub struct ModelProvider {
    auth_manager: Option<Arc<AuthManager>>,
}

pub type SharedModelProvider = Arc<ModelProvider>;

pub fn create_model_provider(auth_manager: Option<Arc<AuthManager>>) -> SharedModelProvider {
    Arc::new(ModelProvider { auth_manager })
}

pub(crate) fn request_api_provider(auth_manager: Option<&AuthManager>) -> Result<Provider> {
    // Source builds report 0.0.0. The service's list and inference requests
    // must advertise the same compatible client version.
    let package_version = env!("CARGO_PKG_VERSION");
    let version = codex_models_manager::source_build_client_version(package_version)
        .unwrap_or(package_version);
    let mut headers = http::HeaderMap::new();
    headers.insert("version", http::HeaderValue::from_static(version));
    if version != package_version {
        let originator = codex_login::default_client::originator().value;
        let user_agent = codex_login::default_client::get_codex_user_agent();
        if let Some(rest) = user_agent.strip_prefix(&format!("{originator}/{package_version}"))
            && let Ok(user_agent) =
                http::HeaderValue::from_str(&format!("{originator}/{version}{rest}"))
        {
            headers.insert(http::header::USER_AGENT, user_agent);
        }
    }
    let provider = Provider::chatgpt_codex(headers);
    // Credentials and requests stay bound to the endpoint of this account authority.
    match auth_manager.and_then(AuthManager::openai_base_url) {
        Some(base_url) => url::Url::parse(base_url)
            .map(|base_url| provider.with_base_url(base_url))
            .map_err(|err| CodexErr::InvalidRequest(format!("invalid openai_base_url: {err}"))),
        None => Ok(provider),
    }
}

impl ModelProvider {
    // Provider support, not authorization or per-turn tool availability.
    pub const SUPPORTS_IMAGE_GENERATION: bool = true;
    pub const SUPPORTS_WEB_SEARCH: bool = true;

    pub fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.auth_manager.clone()
    }

    pub fn missing_required_credentials(&self) -> bool {
        self.auth_manager
            .as_ref()
            .is_none_or(|manager| !manager.has_auth())
    }

    pub fn supports_attestation(&self) -> bool {
        let auth = self.auth_manager.as_ref().and_then(|manager| manager.auth_cached());
        self.supports_attestation_for_auth(auth.as_ref())
    }

    pub fn supports_attestation_for_auth(&self, auth: Option<&CodexAuth>) -> bool {
        auth.is_some()
    }

    pub async fn auth(&self) -> Option<CodexAuth> {
        match self.auth_manager.as_ref() {
            Some(manager) => manager.auth().await,
            None => None,
        }
    }

    pub async fn resolve_unscoped_client_setup(&self) -> Result<(Provider, SharedAuthProvider)> {
        let (_, resolved) = resolve_unscoped_provider_auth(self.auth_manager.as_ref()).await?;
        Ok((request_api_provider(self.auth_manager.as_deref())?, resolved))
    }

    pub async fn resolve_client_setup(&self) -> Result<ResolvedModelProviderClientSetup> {
        let manager = self.auth_manager.as_ref().ok_or_else(crate::auth::missing_codex_auth)?;
        let (auth, epoch) = crate::auth::load_unscoped_provider_auth(manager).await?;
        let auth = auth.ok_or_else(crate::auth::missing_codex_auth)?;
        let resolved_auth = resolve_provider_auth_for_scope(manager, &auth, epoch)?;
        if manager.policy_auth_snapshot()?.0 != epoch {
            return Err(CodexErr::UnsupportedOperation(
                "authentication changed while preparing request; rebuild request state".into(),
            ));
        }
        Ok(ResolvedModelProviderClientSetup {
            auth: Some(auth),
            api_provider: request_api_provider(Some(manager.as_ref()))?,
            resolved_auth,
        })
    }

    pub fn account_state(&self) -> ProviderAccountResult {
        let Some(manager) = &self.auth_manager else {
            return Ok(None);
        };
        manager.check_auth_load().map_err(|err| {
            codex_login::AuthFileSizeError::from_io(&err).map_or_else(
                || ProviderAccountError::CredentialsUnavailable(err.kind()),
                ProviderAccountError::AuthFileTooLarge,
            )
        })?;
        let Some(auth) = manager.auth_cached() else {
            return Ok(None);
        };
        if manager.refresh_failure_for_auth(&auth).is_some() {
            return Ok(None);
        }
        let email = auth.get_account_email();
        auth.account_plan_type()
            .map(|plan_type| Some(ProviderAccount { email, plan_type }))
            .ok_or(ProviderAccountError::MissingChatgptAccountDetails)
    }

    /// Compare metadata scope to the credentials already resolved for this request.
    pub fn validate_model_catalog_identity(
        &self,
        expected_identity: Option<&str>,
        auth: Option<&CodexAuth>,
    ) -> Result<()> {
        let request_identity = OpenAiModelsEndpoint::cache_identity_for_auth_identity(
            crate::models_endpoint::service_base_url(self.auth_manager.as_deref()),
            crate::auth::provider_cache_auth_identity_for_auth(auth, self.auth_manager.as_deref()),
        );
        if auth.is_none() || expected_identity != Some(request_identity.as_str()) {
            return Err(CodexErr::InvalidRequest(
                "model metadata does not match the request account; reselect from the current catalog"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn models_manager(&self, codex_home: PathBuf) -> SharedModelsManager {
        let endpoint = Arc::new(OpenAiModelsEndpoint::new(self.auth_manager.clone()));
        let identity_endpoint = Arc::clone(&endpoint);
        let cache_identity: ModelsCacheIdentity =
            Arc::new(move || identity_endpoint.current_cache_identity());
        Arc::new(OpenAiModelsManager::new(codex_home, endpoint, cache_identity))
    }
}
