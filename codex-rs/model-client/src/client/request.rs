//! Assemble Responses requests, including the schema and immutable Lite prefix caches.

use std::num::NonZeroUsize;
use std::sync::Arc;

use codex_api::Reasoning;
use codex_api::ReasoningContext;
use codex_api::ResponsesApiRequest;
use codex_api::TextControls;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use lru::LruCache;
use sha2::Digest;
use sha2::Sha256;
use tracing::trace;
use tracing::warn;
use uuid::Uuid;

use crate::client_common::Prompt;
use crate::responses_metadata::CodexResponsesMetadata;
use super::{
    CacheComparisonCompletion, CurrentClientSetup, ModelClient, RESPONSES_ENDPOINT,
    validate_request_effort_for_model,
};

const REQUEST_SCHEMA_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RequestSchemaCacheKey([u8; 32]);

#[derive(Debug, Clone)]
struct RequestSchemaCacheValue {
    tools: Arc<[serde_json::Value]>,
    text: Option<TextControls>,
}

#[derive(Debug)]
pub(super) struct RequestSchemaSerializationCache {
    entries: LruCache<RequestSchemaCacheKey, RequestSchemaCacheValue>,
}

impl Default for RequestSchemaSerializationCache {
    fn default() -> Self {
        Self {
            entries: LruCache::new(
                NonZeroUsize::new(REQUEST_SCHEMA_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            ),
        }
    }
}

impl RequestSchemaSerializationCache {
    fn get(&mut self, key: RequestSchemaCacheKey) -> Option<RequestSchemaCacheValue> {
        let value = self.entries.get(&key)?.clone();
        Some(value)
    }

    fn insert(&mut self, key: RequestSchemaCacheKey, value: RequestSchemaCacheValue) {
        self.entries.put(key, value);
    }
}

fn base_developer_message(instructions: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText {
            text: instructions.to_owned(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// The last immutable Lite envelope. Never holds conversation history or
/// request settings. A different policy or tool artifact is a miss.
#[derive(Debug, Default)]
pub(super) struct ResponsesLitePrefixCache(Arc<[ResponseItem]>, [u8; 32]);

impl ResponsesLitePrefixCache {
    fn matches(&self, instructions: &str, tools: &Arc<[serde_json::Value]>) -> bool {
        let (policy, catalog) = match self.0.as_ref() {
            [policy, catalog] => (Some(policy), catalog),
            [catalog] => (None, catalog),
            _ => return false,
        };
        matches!(catalog, ResponseItem::AdditionalTools { tools: previous, .. }
            if Arc::ptr_eq(previous, tools))
            && match policy {
                None => instructions.is_empty(),
                Some(ResponseItem::Message { content, .. }) => {
                    matches!(content.as_slice(), [ContentItem::InputText { text }]
                        if text == instructions)
                }
                Some(_) => false,
            }
    }

    fn get_or_build(
        &mut self,
        instructions: &str,
        tools: Arc<[serde_json::Value]>,
    ) -> serde_json::Result<(Arc<[ResponseItem]>, [u8; 32], bool)> {
        if self.matches(instructions, &tools) {
            return Ok((Arc::clone(&self.0), self.1, true));
        }

        let mut items = Vec::with_capacity(if instructions.is_empty() { 1 } else { 2 });
        if !instructions.is_empty() {
            items.push(base_developer_message(instructions));
        }
        items.push(ResponseItem::AdditionalTools {
            id: None,
            role: "developer".to_string(),
            tools,
        });
        // Only hash the static policy/catalog on a cache miss, never history.
        self.1 = Sha256::digest(serde_json::to_vec(&items)?).into();
        self.0 = items.into();
        Ok((Arc::clone(&self.0), self.1, false))
    }
}

impl CurrentClientSetup {
    fn shared_prompt_cache_key(
        &self,
        model: &str,
        metadata: &CodexResponsesMetadata,
        prefix: [u8; 32],
    ) -> Option<String> {
        use crate::responses_metadata::CodexResponsesRequestKind;

        if !matches!(
            metadata.request_kind,
            Some(CodexResponsesRequestKind::Turn | CodexResponsesRequestKind::Compaction(_))
        ) {
            return None;
        }
        let scope = self.shared_cache_scope(model, metadata)?;
        let key = Uuid::new_v5(&scope, &[b"codex:shared-prompt-cache:v2:".as_slice(), &prefix].concat());
        trace!(target: "codex_core::client", scope_mode = "account_user_epoch_v2",
            auth_epoch = ?self.auth_policy_epoch, scope = ?&scope.as_bytes()[..6],
            prefix_abi = ?&prefix[..4], "shared cache isolation");
        Some(key.to_string())
    }

    /// The Responses `session-id` header is a cache-affinity input on the
    /// ChatGPT route. A distinct value can still get a warm prefix; it does not
    /// guarantee a cache miss. Within the shared accounting scope KD4 sends one
    /// value across threads. A WebSocket keeps its handshake value, so this
    /// policy does not depend on the request kind. `thread-id` and request
    /// metadata still carry the caller's own identities.
    pub(super) fn transport_session_id(&self, model: &str, metadata: &CodexResponsesMetadata) -> String {
        match self.shared_cache_scope(model, metadata) {
            Some(scope) => Uuid::new_v5(&scope, b"codex:shared-transport-session:v2").to_string(),
            None => metadata.transport_session_id(),
        }
    }

    /// Share only within a managed account, seat, route and credential epoch.
    fn shared_cache_scope(
        &self,
        model: &str,
        metadata: &CodexResponsesMetadata,
    ) -> Option<Uuid> {
        // On GPT-5.6 and later the provider handles prefix placement; the key
        // only needs to separate cache accounting, not individual sessions.
        let version = model.strip_prefix("gpt-")?.split('-').next()?;
        let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
        if (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?) < (5, 6) {
            return None;
        }

        // Keep malformed installations on the existing unshared fallback.
        Uuid::parse_str(&metadata.installation_id).ok()?;
        let namespace = Uuid::from_u128(0xcbaac306_ee35_44d5_85a3_9fa07929f996);
        let scope = Uuid::new_v5(&namespace, &self.cache_comparison_scope()?);
        Some(Uuid::new_v5(&scope, model.as_bytes()))
    }

    fn cache_comparison_scope(&self) -> Option<[u8; 32]> {
        let auth = self.auth.as_ref()?;
        // Only a managed resolution supplies a request-bound lifecycle. An
        // account ID alone does not distinguish users in the same workspace.
        let epoch = self.auth_policy_epoch?;
        use crate::account_identity::AccountChangeIdentity;
        let identity = AccountChangeIdentity::from_auth(auth)?;
        let user = auth.get_chatgpt_user_id()?;
        if identity.as_str().trim().is_empty() || user.trim().is_empty() {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"CODEX-CACHE-COMPARISON-SCOPE-V2\0");
        let mut field = |bytes: &[u8]| {
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        };
        let route = self.api_provider.url_for_path(RESPONSES_ENDPOINT);
        field(route.as_bytes());
        field(&epoch.to_be_bytes());
        field(&[u8::from(auth.is_fedramp_account())]);
        field(identity.as_str().as_bytes());
        field(user.as_bytes());
        // Include delegation/actor identity when present and the provider's
        // transport headers.
        let actor = self.api_auth.connection_identity();
        field(actor.as_deref().unwrap_or_default());
        let mut headers: Vec<_> = self.api_provider.headers().iter().collect();
        headers.sort_unstable_by(|(a, av), (b, bv)| {
            (a.as_str(), av.as_bytes()).cmp(&(b.as_str(), bv.as_bytes()))
        });
        for (name, value) in headers {
            field(name.as_str().as_bytes());
            field(value.as_bytes());
        }
        // Never log the identity fields or send them as cache keys.
        Some(hasher.finalize().into())
    }
}

impl ModelClient {
    fn named_exec_cache_key(&self, metadata: &CodexResponsesMetadata) -> Option<String> {
        if let Some(group) = self.state.exec_cache_group
            && let Ok(installation) = Uuid::parse_str(&metadata.installation_id)
            && !matches!(metadata.request_kind, Some(crate::responses_metadata::CodexResponsesRequestKind::Auxiliary))
        {
            return Some(Uuid::new_v5(&installation, group.as_bytes()).to_string());
        }
        None
    }

    fn build_reasoning(
        model_info: &ModelInfo,
        request_effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
    ) -> Option<Reasoning> {
        if request_effort.is_some() || model_info.supports_reasoning_summaries {
            Some(Reasoning {
                // Sampling and compaction callers resolve their raw
                // configured effort exactly once. In particular, do not feed an
                // already-normalized request effort (such as ultra -> max) back
                // through model capability normalization here.
                // Validate Persistent under its catalog name and keep it in
                // client settings. Only the Responses payload uses "disabled".
                effort: request_effort.map(|effort| match effort {
                    ReasoningEffortConfig::Custom(value) if value == "persistent" => {
                        ReasoningEffortConfig::Custom("disabled".into())
                    }
                    other => other,
                }),
                summary: if !model_info.supports_reasoning_summaries
                    || summary == ReasoningSummaryConfig::None
                {
                    None
                } else {
                    Some(summary)
                },
                context: Some(ReasoningContext::AllTurns),
            })
        } else {
            None
        }
    }

    fn request_schema_cache_key(
        prompt: &Prompt,
        verbosity: Option<VerbosityConfig>,
    ) -> serde_json::Result<RequestSchemaCacheKey> {
        let artifact_digest = prompt.tools.digest();
        let tool_identity = prompt
            .digests
            .tools
            .filter(|digest| *digest == artifact_digest)
            .unwrap_or(artifact_digest);
        // Cache the representation the provider actually receives. Using
        // Value equality here would also merge differently ordered properties.
        let schema_identity = prompt.request_output_schema_identity()?;
        let serialized = serde_json::to_vec(&(tool_identity, schema_identity, verbosity))?;
        let mut hasher = Sha256::new();
        hasher.update(b"codex.request-schema-cache.v3");
        hasher.update((serialized.len() as u64).to_be_bytes());
        hasher.update(serialized);
        Ok(RequestSchemaCacheKey(hasher.finalize().into()))
    }

    fn request_schema_components(
        &self,
        prompt: &Prompt,
        verbosity: Option<VerbosityConfig>,
    ) -> Result<RequestSchemaCacheValue> {
        let key = Self::request_schema_cache_key(prompt, verbosity)?;
        {
            let mut cache = self
                .state
                .request_schema_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(value) = cache.get(key) {
                trace!(target: "codex_core::client", "request schema serialization cache hit");
                return Ok(value);
            }
        }

        let value = RequestSchemaCacheValue {
            tools: prompt.tools.responses_api_tools()?,
            text: prompt.request_text_controls(verbosity),
        };
        let mut cache = self
            .state
            .request_schema_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = cache.get(key) {
            // Another request populated the same immutable entry while this
            // request serialized outside the lock.
            return Ok(value);
        }
        cache.insert(key, value.clone());
        Ok(value)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_responses_request(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<ResponsesApiRequest> {
        self.build_responses_request_with_input(
            setup,
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
            /* use_stable_context_fallback */ false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_responses_request_with_input(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        use_stable_context_fallback: bool,
    ) -> Result<ResponsesApiRequest> {
        self.build_responses_request_with_fallbacks(
            setup,
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
            use_stable_context_fallback,
            /* use_tool_history_fallback */ false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn build_responses_request_with_fallbacks(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        use_stable_context_fallback: bool,
        use_tool_history_fallback: bool,
    ) -> Result<ResponsesApiRequest> {
        self.state.provider.validate_model_catalog_identity(
            model_info.catalog_identity.as_deref(),
            setup.auth.as_ref(),
        )?;
        validate_request_effort_for_model(model_info, effort.as_ref())
            .map_err(CodexErr::InvalidRequest)?;
        model_info.validate_explicit_flex(service_tier.as_deref())
            .map_err(CodexErr::InvalidRequest)?;
        // The sparse wire projection below owns both downsize and Lite stripping.
        let (source, formatted) =
            prompt.formatted_request_projection(use_stable_context_fallback, use_tool_history_fallback);
        // Saved updates remain durable, but must not reach an unsupported model/provider.
        // Continuation compaction requests can reuse the same effort updates
        // as their source turn.
        let keep_update_for_compaction = matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
        );
        let strip_configuration_updates = !model_info.supports_reasoning_effort_updates
            || self.state.session_source.is_non_root_agent()
            || matches!(effort.as_ref(), None | Some(ReasoningEffortConfig::Custom(_)))
            || !(keep_update_for_compaction
                || matches!(
                    responses_metadata.request_kind,
                    Some(crate::responses_metadata::CodexResponsesRequestKind::Turn)
                ));
        if !model_info
            .input_modalities
            .contains(&codex_protocol::openai_models::InputModality::Image)
        {
            let image_count = crate::image_preparation::image_input_count(&source);
            if image_count != 0 {
                return Err(CodexErr::Fatal(format!(
                    "Model {} cannot receive {image_count} required image attachment(s); select an image-capable model.",
                    model_info.slug,
                )));
            }
        }
        let mut input = crate::image_preparation::for_model_image_detail_async(
            source,
            formatted,
            model_info.supports_image_detail_original,
        ).await.map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
        if strip_configuration_updates
            && input.iter().any(|item| matches!(item, ResponseItem::ConfigurationUpdate { .. }))
        {
            input = input.iter()
                .filter(|item| !matches!(item, ResponseItem::ConfigurationUpdate { .. }))
                .cloned()
                .collect::<Vec<_>>()
                .into();
        }
        let verbosity = if model_info.support_verbosity {
            self.state.model_verbosity.or(model_info.default_verbosity)
        } else {
            if self.state.model_verbosity.is_some() {
                warn!(target: "codex_core::client",
                    "model_verbosity is set but ignored as the model does not support verbosity: {}",
                    model_info.slug
                );
            }
            None
        };
        let RequestSchemaCacheValue { tools, text } =
            self.request_schema_components(prompt, verbosity)?;
        let named_cache_key = self.named_exec_cache_key(responses_metadata);
        let (prefix, prefix_digest, reused) = self
            .state
            .responses_lite_prefix
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_build(&prompt.base_instructions, tools)?;
        trace!(target: "codex_core::client", reused, "assembled Responses Lite prefix");
        // Keep base policy first, then any workspace-independent context that
        // participates in reuse through the catalog. Workspace-specific context
        // remains after the catalog.
        let hoisted = if !prompt.base_instructions.is_empty() {
            codex_conversation::stable_context::envelope_shared_context_indices(input.history_iter())
        } else {
            Vec::new()
        };
        let input = input.with_shared_envelope(prefix).with_hoisted_history(1, hoisted);
        let reasoning = Self::build_reasoning(model_info, effort, summary);
        let include = if reasoning.is_some() {
            vec!["reasoning.encrypted_content".to_string()]
        } else {
            Vec::new()
        };
        let prompt_cache_key = Some(
            named_cache_key
                .or_else(|| setup.shared_prompt_cache_key(&model_info.slug, responses_metadata, prefix_digest))
                .unwrap_or_else(|| responses_metadata.prompt_cache_routing_id()),
        );
        let service_tier = model_info.service_tier_for_request(service_tier);
        let request = ResponsesApiRequest {
            model: model_info.slug.clone(),
            input,
            tool_choice: prompt.responses_tool_choice().to_string(),
            parallel_tool_calls: false,
            reasoning,
            store: false,
            stream: true,
            include,
            service_tier,
            prompt_cache_key,
            prompt_cache_options: None,
            text,
            client_metadata: Some(responses_metadata.client_metadata()),
        };
        Ok(request)
    }

    /// Diagnostics are metadata only. Resolve their authority at dispatch,
    /// not when composing a speculative or unsupported request.
    pub(super) fn attach_cache_comparison(
        &self,
        setup: &CurrentClientSetup,
        model_info: &ModelInfo,
        request: &mut ResponsesApiRequest,
    ) -> Option<CacheComparisonCompletion> {
        let version = model_info.slug.strip_prefix("gpt-")?.split('-').next()?;
        let mut parts = version.split('.');
        let version = (parts.next()?.parse::<u32>().ok()?, parts.next().unwrap_or("0").parse().ok()?);
        if version < (5, 6) {
            return None;
        }
        let scope = setup.cache_comparison_scope()?;
        let owner = &self.state.prompt_context_measurements;
        request.prompt_cache_options = owner.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest_cache_comparison.as_ref()
            .filter(|(previous_scope, _)| *previous_scope == scope)
            .map(|(_, id)| codex_api::PromptCacheOptions { comparison_response_id: id.clone() });
        Some(CacheComparisonCompletion {
            scope, owner: Arc::clone(owner), connection: String::new(), incremental: false,
        })
    }
}
