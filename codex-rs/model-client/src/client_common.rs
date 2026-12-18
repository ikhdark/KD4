mod calibration;
mod repeated_bodies;

pub use calibration::{PromptCalibrationBasis, RequestOutputSchema, output_schema_tokens};
pub use codex_api::ResponseEvent;

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use codex_api::ResponsesInput;
use codex_api::response_event_channel::ResponseEventReceiver;
use codex_conversation::context::PromptProvenanceSidecar;
use codex_conversation::stable_context::StableContextManifest;
use codex_conversation::tool_history::ToolHistorySubstitution;
use codex_protocol::error::Result;
use codex_protocol::items::is_hook_prompt_message_id;
use codex_protocol::items::project_hook_prompt_messages_for_model;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::TurnTimingState;
use futures::Stream;
use tokio_util::sync::CancellationToken;

/// Stable identities of the three model-visible prompt domains that dominate
/// request-prefix comparison. They are computed by their owning assembly
/// stages and carried alongside the prompt; they never enter the wire payload.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PromptDigests {
    pub instructions: Option<[u8; 32]>,
    pub tools: Option<[u8; 32]>,
    pub history: Option<[u8; 32]>,
}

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
    // Admission and dispatch share one immutable history projection per source.
    // Weak source identity fences later mutations without retaining old histories.
    pub formatted_inputs: Arc<Mutex<Vec<Arc<FormattedPromptInput>>>>,

    /// Complete normalized input retained for fail-open dispatch if a
    /// transport cannot establish a fresh non-inheriting provider baseline.
    pub stable_context_fallback_input: Arc<[ResponseItem]>,

    /// Same stable-context projection as `input`, but with completed-tool
    /// receipts left as their previously exposed bounded outputs.
    pub tool_history_fallback_input: Arc<[ResponseItem]>,

    /// Fully fail-open input: stable context is restored and completed-tool
    /// receipts remain unreplaced.
    pub stable_context_tool_history_fallback_input: Arc<[ResponseItem]>,

    /// Receipt substitutions applied to `input`. This metadata is never sent
    /// to a provider; it gates provider-prefix invalidation.
    pub tool_history_substitutions: Arc<[ToolHistorySubstitution]>,

    /// Receipt substitutions applied to `stable_context_fallback_input`.
    pub stable_context_fallback_tool_history_substitutions: Arc<[ToolHistorySubstitution]>,

    /// Internal-only context identity and accounting sidecar. This field is
    /// never serialized into a provider request.
    pub stable_context_manifest: StableContextManifest,

    /// Deferred request-dynamic accounting resolved by post-dispatch
    /// diagnostics. This field is never serialized into a provider request.
    pub deferred_dynamic_history: Option<DeferredDynamicHistoryMeasurement>,

    /// Measurement-only response-item provenance. It is never serialized.
    pub prompt_provenance: PromptProvenanceSidecar,

    /// Precomputed model-visible identities reused by request serialization,
    /// prefix comparisons, and telemetry baselines.
    pub digests: PromptDigests,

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

    /// Whether the Responses API should strictly validate `output_schema`.
    pub output_schema_strict: bool,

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
            stable_context_fallback_input: Arc::from([]),
            tool_history_fallback_input: Arc::from([]),
            stable_context_tool_history_fallback_input: Arc::from([]),
            tool_history_substitutions: Arc::from([]),
            stable_context_fallback_tool_history_substitutions: Arc::from([]),
            stable_context_manifest: StableContextManifest::default(),
            deferred_dynamic_history: None,
            prompt_provenance: PromptProvenanceSidecar::default(),
            digests: PromptDigests::default(),
            tools: Arc::new(ToolSchemaArtifact::default()),
            tool_calls_disabled: false,
            tool_ban_local_only: false,
            soft_limit_waiver: false,
            base_instructions: codex_protocol::models::default_base_instructions_shared(),
            output_schema: None,
            output_schema_strict: true,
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
    /// `self.input`, not an incremental transport suffix or a fallback input.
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

    fn history_projection(&self, source: &Arc<[ResponseItem]>) -> Arc<FormattedPromptInput> {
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
        // Work on the selected complete request, never borrowing a reference
        // owner from a different prompt or fallback that may not reach the model.
        let mut overrides = repeated_bodies::deduplicate(source);
        for (index, item) in source.iter().enumerate() {
            // Keep the original retirement record (including every proof)
            // in rollout and replay history. Admission, billing estimates and
            // dispatch share this lean model-only projection.
            if let ResponseItem::Message { role, content, .. } = item
                && role == "developer"
                && let [ContentItem::InputText { text }] = content.as_slice()
                && codex_conversation::tool_history::is_pressure_retirement_checkpoint_text(text)
                && let Some(body) = text.strip_prefix("<completed_phase_checkpoint>\n")
                    .and_then(|s| s.strip_suffix("\n</completed_phase_checkpoint>"))
                && let Ok(mut payload) = serde_json::from_str::<serde_json::Value>(body)
                && payload.as_object_mut().and_then(|p|p.remove("lifecycle")).is_some()
            {
                let mut lean = item.clone();
                if let ResponseItem::Message { content, .. } = &mut lean {
                    content[0] = ContentItem::InputText {
                        text: format!("<completed_phase_checkpoint>\n{payload}\n</completed_phase_checkpoint>"),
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

    /// Sparse views of each distinct admission candidate, including fallbacks.
    pub fn get_formatted_admission_views(&self) -> Vec<ResponsesInput> {
        self.distinct_admission_sources()
            .map(|source| self.history_projection(source).admission_view(source))
            .collect()
    }

    fn distinct_admission_sources(&self) -> impl Iterator<Item = &Arc<[ResponseItem]>> {
        let sources = [
            &self.input,
            &self.stable_context_fallback_input,
            &self.tool_history_fallback_input,
            &self.stable_context_tool_history_fallback_input,
        ];
        sources.into_iter().enumerate().filter_map(move |(index, source)| {
            (!sources[..index].iter().any(|previous| Arc::ptr_eq(previous, source)))
                .then_some(source)
        })
    }

    pub(crate) fn formatted_request_projection(
        &self,
        stable_context_fallback: bool,
        tool_history_fallback: bool,
    ) -> (Arc<[ResponseItem]>, Arc<PromptItemOverrides>) {
        let source = match (stable_context_fallback, tool_history_fallback) {
            (false, false) => &self.input,
            (true, false) => &self.stable_context_fallback_input,
            (false, true) => &self.tool_history_fallback_input,
            (true, true) => &self.stable_context_tool_history_fallback_input,
        };
        // Dispatch needs the original detail to choose whether to resize an image.
        let projection = self.history_projection(source);
        (Arc::clone(source), Arc::clone(&projection.dispatch_overrides))
    }

    pub fn tool_history_substitutions_for_request(
        &self,
        use_stable_context_fallback: bool,
    ) -> &[ToolHistorySubstitution] {
        if use_stable_context_fallback {
            &self.stable_context_fallback_tool_history_substitutions
        } else {
            &self.tool_history_substitutions
        }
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

pub struct ResponseStream {
    pub rx_event: ResponseEventReceiver<codex_protocol::error::CodexErr>,
    pub attempt_identity: Option<ResponseAttemptIdentity>,
    pub(crate) prepared_attempt_identity: Option<ResponseAttemptIdentity>,
    /// Signals the mapper task that the consumer stopped polling before the
    /// provider stream reached its own terminal event.
    pub consumer_dropped: CancellationToken,
    pub(crate) text_delivery: Option<Arc<TurnTimingState>>,
    pub(crate) received_nonempty_text: bool,
    /// A retained request capture that overlapped dispatch. It is joined before
    /// the first event is delivered; a capture failure is delivered as that
    /// capture's own non-retryable error instead of any provider event.
    pub(crate) pending_capture: Option<crate::client::PendingRequestCapture>,
    pub(crate) capture_failed: bool,
}

pub use codex_api::ResponseAttemptIdentity;

impl ResponseStream {
    pub fn attempt_identity(&self) -> Option<&ResponseAttemptIdentity> {
        self.attempt_identity.as_ref()
    }

    /// The pre-send context/replay identity. Safe HTTP redispatch can use a
    /// different physical ID without rebuilding the admitted request.
    pub fn prepared_attempt_identity(&self) -> Option<&ResponseAttemptIdentity> {
        self.prepared_attempt_identity.as_ref()
    }
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.capture_failed {
            return Poll::Ready(None);
        }
        if let Some(capture) = self.pending_capture.as_mut() {
            let joined = match std::future::Future::poll(capture.as_mut(), cx) {
                Poll::Ready(joined) => joined,
                Poll::Pending => return Poll::Pending,
            };
            self.pending_capture = None;
            if let Err(error) = joined {
                self.capture_failed = true;
                self.consumer_dropped.cancel();
                // Drop queued provider events and wake a mapper blocked on a send.
                // No text inventory can be certified when this gate never opened.
                self.rx_event = codex_api::response_event_channel::response_event_channel(1).1;
                return Poll::Ready(Some(Err(error)));
            }
        }
        if self.text_delivery.is_none() {
            return self.rx_event.poll_recv(cx);
        }
        let event = match self.rx_event.poll_recv_charged(cx) {
            Poll::Ready(Some(event)) => event,
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => return Poll::Pending,
        };
        let finish_text_delivery = match event.event() {
            Ok(ResponseEvent::OutputTextDelta(text)) if !text.is_empty() => {
                self.received_nonempty_text = true;
                if let Some(timing) = &self.text_delivery {
                    timing.record_text_received(event.delivery_tag(), text);
                }
                false
            }
            Ok(ResponseEvent::Completed { .. }) => true,
            // A drained empty failure leaves no partial text inventory to certify.
            Err(_) => !self.received_nonempty_text,
            _ => false,
        };
        if finish_text_delivery && let Some(timing) = self.text_delivery.take() {
            timing.finish_text_delivery_stream();
        }
        Poll::Ready(Some(event.into_event()))
    }
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        self.consumer_dropped.cancel();
    }
}
