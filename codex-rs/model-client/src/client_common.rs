//! The prompt and its derived formatted input.

mod calibration;
mod repeated_bodies;
mod response_stream;

pub use calibration::{PromptCalibrationBasis, RequestOutputSchema};
pub use codex_api::ResponseEvent;
pub use codex_api::{QuotaContext, QuotaSource};
pub use repeated_bodies::LayoutChoices;
pub(crate) use repeated_bodies::standalone_projection_matches;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;

use codex_api::ResponsesInput;
use codex_conversation::context::PromptProvenanceSidecar;
use codex_conversation::stable_context::StableContextManifest;
use codex_conversation::tool_history::phase_checkpoint_body;
use codex_conversation::tool_history::phase_checkpoint_text;
use codex_protocol::items::is_hook_prompt_message_id;
use codex_protocol::items::project_hook_prompt_messages_for_model;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
pub use response_stream::ResponseStream;

pub use codex_tools::ToolSchemaArtifact;

/// Request-dynamic history accounting that is intentionally resolved only by
/// post-dispatch diagnostics. Clones share the same result so unchanged
/// transport retries do not repeat serialization or token scanning.
#[derive(Debug, Clone)]
pub struct DeferredDynamicHistoryMeasurement {
    stable_input_bytes: u64,
    stable_input_tokens: i64,
    measured_manifest: Arc<OnceLock<StableContextManifest>>,
}

impl DeferredDynamicHistoryMeasurement {
    pub fn new(stable_input_bytes: u64, stable_input_tokens: i64) -> Self {
        Self {
            stable_input_bytes,
            stable_input_tokens,
            measured_manifest: Arc::new(OnceLock::new()),
        }
    }

    fn measure(
        &self,
        input: &[ResponseItem],
        manifest: &StableContextManifest,
    ) -> StableContextManifest {
        self.measured_manifest
            .get_or_init(|| {
                let input_bytes = serde_json::to_vec(input).unwrap_or_default();
                self.measure_bytes(&input_bytes, manifest)
            })
            .clone()
    }

    fn measure_serialized(
        &self,
        input_bytes: &[u8],
        manifest: &StableContextManifest,
    ) -> StableContextManifest {
        self.measured_manifest
            .get_or_init(|| self.measure_bytes(input_bytes, manifest))
            .clone()
    }

    fn measure_bytes(
        &self,
        input_bytes: &[u8],
        manifest: &StableContextManifest,
    ) -> StableContextManifest {
        let dynamic_bytes = u64::try_from(input_bytes.len())
            .unwrap_or(u64::MAX)
            .saturating_sub(self.stable_input_bytes);
        let dynamic_tokens = i64::try_from(codex_utils_output_truncation::approx_token_count(
            std::str::from_utf8(input_bytes).unwrap_or_default(),
        ))
        .unwrap_or(i64::MAX)
        .saturating_sub(self.stable_input_tokens)
        .max(0);
        manifest.add_dynamic_history(input_bytes, dynamic_bytes, dynamic_tokens)
    }

}

pub(crate) type PromptItemOverrides = BTreeMap<usize, Arc<ResponseItem>>;

#[derive(Debug)]
pub struct FormattedPromptInput {
    source: Weak<[ResponseItem]>,
    dispatch_overrides: Arc<PromptItemOverrides>,
    admission_overrides: OnceLock<Arc<PromptItemOverrides>>,
}

/// API request payload for a single model turn
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Conversation context input items.
    pub input: Arc<[ResponseItem]>,
    /// Exact pre-projection retirement state, retained locally at dispatch only.
    pub replay_snapshot: Option<codex_conversation::context_manager::SamplingReplaySnapshot>,
    // Admission and dispatch share one immutable formatting of each input.
    // Weak source identity fences later mutations without retaining old histories.
    pub formatted_inputs: Arc<Mutex<Vec<Arc<FormattedPromptInput>>>>,
    /// Shared by the thread's prompts, so that formatting one reuses the layouts of the last.
    pub layout_choices: Arc<LayoutChoices>,

    /// Internal-only context identity and accounting sidecar. This field is
    /// never serialized into a provider request.
    pub stable_context_manifest: StableContextManifest,

    /// Deferred request-dynamic accounting resolved by post-dispatch
    /// diagnostics. This field is never serialized into a provider request.
    pub deferred_dynamic_history: Option<DeferredDynamicHistoryMeasurement>,

    /// Measurement-only response-item provenance. It is never serialized.
    pub prompt_provenance: PromptProvenanceSidecar,

    /// Tools available to the model, including additional tools sourced from
    /// external MCP servers.
    pub tools: Arc<ToolSchemaArtifact>,


    /// Keep schemas stable while forbidding calls on a terminal continuation.
    pub tool_calls_disabled: bool,
    /// Leave the ban to local dispatch and send `tool_choice: auto`. Under
    /// `tool_choice: none` the provider rebuilds the prompt without earlier
    /// reasoning, so its prompt cache ends at the first reasoning item.
    pub tool_ban_local_only: bool,
    /// One explicitly selected soft-limit deferral; never bypasses the hard window.
    pub soft_limit_waiver: bool,

    pub base_instructions: Arc<str>,

    /// Optional the output schema for the model's response.
    pub output_schema: Option<Arc<RequestOutputSchema>>,

    /// Longest provider silence tolerated while waiting for response progress.
    /// Does not change WebSocket connect or send timeouts.
    /// `None` keeps the provider's stream idle timeout. Never serialized.
    pub stream_progress_timeout: Option<Duration>,
}

impl Default for Prompt {
    fn default() -> Self {
        Self {
            input: Arc::from([]),
            replay_snapshot: None,
            formatted_inputs: Arc::new(Mutex::new(Vec::new())),
            layout_choices: Arc::default(),
            stable_context_manifest: StableContextManifest::default(),
            deferred_dynamic_history: None,
            prompt_provenance: PromptProvenanceSidecar::default(),
            tools: Arc::new(ToolSchemaArtifact::default()),
            tool_calls_disabled: false,
            tool_ban_local_only: false,
            soft_limit_waiver: false,
            base_instructions: codex_protocol::models::default_base_instructions_shared(),
            output_schema: None,
            stream_progress_timeout: None,
        }
    }
}

impl Prompt {
    pub(crate) fn responses_tool_choice(&self) -> &'static str {
        if self.tool_calls_disabled && !self.tool_ban_local_only {
            "none"
        } else {
            "auto"
        }
    }

    pub fn measured_stable_context_manifest(&self) -> StableContextManifest {
        self.deferred_dynamic_history.as_ref().map_or_else(
            || self.stable_context_manifest.clone(),
            |measurement| measurement.measure(&self.input, &self.stable_context_manifest),
        )
    }

    /// The caller must verify these are the complete serialized bytes of
    /// `self.input`, not an incremental transport suffix.
    pub fn measured_stable_context_manifest_from_serialized_input(
        &self,
        input_bytes: &[u8],
    ) -> StableContextManifest {
        self.deferred_dynamic_history.as_ref().map_or_else(
            || self.stable_context_manifest.clone(),
            |measurement| {
                measurement.measure_serialized(input_bytes, &self.stable_context_manifest)
            },
        )
    }

    fn formatted_input(&self) -> Arc<FormattedPromptInput> {
        let source = &self.input;
        let identity = Arc::downgrade(source);
        let matches = |entry: &&Arc<FormattedPromptInput>| Weak::ptr_eq(&entry.source, &identity);
        if let Some(projection) = self
            .formatted_inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(matches)
            .cloned()
        {
            return projection;
        }
        // Work on this complete request, never borrowing a reference owner
        // from a different prompt that may not reach the model.
        self.layout_choices.begin_pass();
        let mut overrides = repeated_bodies::deduplicate(source.iter(), &self.layout_choices);
        for (index, item) in source.iter().enumerate() {
            // Keep the original retirement record (including every proof)
            // in rollout and replay history. Admission, billing estimates and
            // dispatch share this lean model-only projection.
            if let ResponseItem::Message { role, content, .. } = item
                && role == "developer"
                && let [ContentItem::InputText { text }] = content.as_slice()
                && let Some(body) = phase_checkpoint_body(text)
                && let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(body)
                && payload.as_object_mut().and_then(|p|p.remove("lifecycle")).is_some()
            {
                let mut lean = item.clone();
                if let ResponseItem::Message { content, .. } = &mut lean {
                    content[0] = ContentItem::InputText {
                        text: phase_checkpoint_text(&payload),
                    };
                }
                overrides.insert(index, Arc::new(lean));
                continue;
            }
            if matches!(item, ResponseItem::Message { id: Some(id), role, .. }
                if role == "user" && is_hook_prompt_message_id(id))
            {
                let projected = project_hook_prompt_messages_for_model(Arc::from([item.clone()]));
                if &projected[0] != item {
                    overrides.insert(index, Arc::new(projected[0].clone()));
                }
            }
        }
        let mut cached = self
            .formatted_inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cached.iter().find(matches) {
            return Arc::clone(entry);
        }
        cached.retain(|entry| entry.source.strong_count() != 0);
        if cached.len() == 8 {
            cached.remove(0);
        }
        let projection = Arc::new(FormattedPromptInput {
            source: identity,
            dispatch_overrides: Arc::new(overrides),
            admission_overrides: OnceLock::new(),
        });
        cached.push(Arc::clone(&projection));
        projection
    }

    /// Sparse view of the input as admission prices it.
    pub fn formatted_admission_view(&self) -> ResponsesInput {
        self.formatted_input().admission_view(&self.input)
    }

    pub(crate) fn formatted_request_projection(
        &self,
    ) -> (Arc<[ResponseItem]>, Arc<PromptItemOverrides>) {
        // Dispatch needs the original detail to choose whether to resize an image.
        let projection = self.formatted_input();
        (Arc::clone(&self.input), Arc::clone(&projection.dispatch_overrides))
    }
}

impl FormattedPromptInput {
    fn admission_view(&self, source: &Arc<[ResponseItem]>) -> ResponsesInput {
        // Admission estimates the detail-free wire shape without resizing image
        // bytes or raising delivery errors. Dispatch handles those separately.
        let overrides = self.admission_overrides.get_or_init(|| {
            let mut overrides = Arc::clone(&self.dispatch_overrides);
            for (index, original) in source.iter().enumerate() {
                let item = overrides.get(&index).map_or(original, Arc::as_ref);
                if crate::image_preparation::has_image_details(item) {
                    let mut replacement = item.clone();
                    strip_image_details(std::slice::from_mut(&mut replacement));
                    Arc::make_mut(&mut overrides).insert(index, Arc::new(replacement));
                }
            }
            overrides
        });
        ResponsesInput::from(Arc::clone(source)).with_history_overrides(Arc::clone(overrides))
    }
}

pub(crate) fn strip_image_details(items: &mut [ResponseItem]) {
    for item in items {
        match item {
            ResponseItem::Message { content, .. } => {
                for content_item in content {
                    if let ContentItem::InputImage { detail, .. } = content_item {
                        *detail = None;
                    }
                }
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(content) = output.content_items_mut() {
                    for content_item in content {
                        if let FunctionCallOutputContentItem::InputImage { detail, .. } =
                            content_item
                        {
                            *detail = None;
                        }
                    }
                }
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::Other => {}
        }
    }
}

pub use codex_api::ResponseAttemptIdentity;
