mod repeated_bodies;

use codex_conversation::context::PromptProvenanceSidecar;
use codex_conversation::stable_context::StableContextManifest;
use codex_conversation::tool_history::ToolHistorySubstitution;
pub use codex_api::ResponseEvent;
use codex_api::ResponsesInput;
use codex_api::TextControls;
use codex_api::response_event_channel::ResponseEventReceiver;
use codex_protocol::config_types::Verbosity;
use codex_protocol::error::Result;
use codex_protocol::items::is_hook_prompt_message_id;
use codex_protocol::items::project_hook_prompt_messages_for_model;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::TurnTimingState;
use futures::Stream;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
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
    use_lite: bool,
    overrides: Arc<PromptItemOverrides>,
    contiguous: Arc<OnceLock<Arc<[ResponseItem]>>>,
}

/// API request payload for a single model turn
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Conversation context input items.
    pub input: Arc<[ResponseItem]>,
    /// Exact pre-projection retirement state, retained locally at dispatch only.
    pub replay_snapshot: Option<codex_conversation::context_manager::SamplingReplaySnapshot>,
    // Admission and dispatch share the selected immutable request projections.
    // Weak source identity fences later mutations without retaining old histories.
    pub formatted_inputs: Arc<Mutex<Vec<FormattedPromptInput>>>,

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

    /// Whether parallel tool calls are permitted for this prompt.
    pub parallel_tool_calls: bool,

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
    /// Does not change HTTP header or WebSocket send timeouts.
    /// `None` keeps the provider's stream idle timeout. Never serialized.
    pub stream_progress_timeout: Option<Duration>,

    /// HTTP Responses header allowance, independent of response progress silence.
    /// `None` keeps the provider default. Never serialized.
    pub http_response_header_timeout: Option<Duration>,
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
            parallel_tool_calls: false,
            tool_calls_disabled: false,
            tool_ban_local_only: false,
            soft_limit_waiver: false,
            base_instructions: codex_protocol::models::default_base_instructions_shared(),
            output_schema: None,
            output_schema_strict: true,
            stream_progress_timeout: None,
            http_response_header_timeout: None,
        }
    }
}

impl Prompt {
    pub fn set_output_schema(&mut self, schema: Option<Value>) {
        self.output_schema = schema.map(|schema| {
            Arc::new(RequestOutputSchema::new(schema, self.output_schema_strict))
        });
    }

    fn output_schema_representation(&self) -> Option<&OutputSchemaRepresentation> {
        self.output_schema
            .as_deref()
            .map(|schema| schema.representation(self.output_schema_strict))
    }

    pub(crate) fn request_output_schema_identity(&self) -> serde_json::Result<Option<[u8; 32]>> {
        self.output_schema_representation()
            .map(OutputSchemaRepresentation::identity)
            .transpose()
    }

    pub(crate) fn request_text_controls(&self, verbosity: Option<Verbosity>) -> Option<TextControls> {
        let verbosity = verbosity.map(Into::into);
        let format = self
            .output_schema_representation()
            .and_then(|schema| schema.text.format.clone());
        (verbosity.is_some() || format.is_some()).then_some(TextControls { verbosity, format })
    }

    /// One content-based recipe for admission and calibration. Images use the
    /// shared modality estimator, never the size of their wire base64 strings.
    pub fn budget_tokens_for_input(&self, input: &[ResponseItem]) -> i64 {
        let schema_tokens = self
            .output_schema_representation()
            .map_or(0, OutputSchemaRepresentation::tokens);
        self.budget_tokens_without_output_schema(input.iter())
            .saturating_add(schema_tokens)
    }

    fn budget_tokens_without_output_schema<'a>(
        &self,
        input: impl Iterator<Item = &'a ResponseItem>,
    ) -> i64 {
        let history = input
            .map(codex_conversation::context_manager::estimate_item_token_count)
            .fold(0i64, i64::saturating_add);
        history
            .saturating_add(
                i64::try_from(self.base_instructions.len().div_ceil(4)).unwrap_or(i64::MAX),
            )
            .saturating_add(
                i64::try_from(self.tools.serialized().len().div_ceil(4)).unwrap_or(i64::MAX),
            )
    }

    pub fn calibration_basis(&self, input: Arc<[ResponseItem]>) -> PromptCalibrationBasis {
        self.calibration_basis_with_prefix(input, 0)
    }

    /// Match request preparation's item-identity policy without changing content.
    pub fn calibration_basis_for_provider(
        &self,
        input: Arc<[ResponseItem]>,
        input_start: usize,
        is_openai: bool,
    ) -> PromptCalibrationBasis {
        self.calibration_basis_for_provider_view(input.into(), input_start, is_openai)
    }

    pub fn calibration_basis_for_provider_view(
        &self,
        mut input: ResponsesInput,
        input_start: usize,
        is_openai: bool,
    ) -> PromptCalibrationBasis {
        input.rewrite_items(|item| {
            let strip_id = item.id().is_some_and(|id| {
                !is_openai || !id.is_prefixed() || (id.len() > 64 && id.chars().take(65).count() > 64)
            });
            if !strip_id
                && (is_openai || item.internal_chat_message_metadata_passthrough().is_none())
            {
                return None;
            }
            let mut replacement = item.clone();
            if strip_id {
                replacement.set_id(None);
            }
            if !is_openai {
                replacement.clear_internal_chat_message_metadata_passthrough();
            }
            Some(replacement)
        });
        self.calibration_basis_for_view(input, input_start)
    }

    pub fn calibration_basis_with_prefix(
        &self,
        input: Arc<[ResponseItem]>,
        input_start: usize,
    ) -> PromptCalibrationBasis {
        self.calibration_basis_for_view(input.into(), input_start)
    }

    pub(crate) fn responses_tool_choice(&self) -> &'static str {
        if self.tool_calls_disabled && !self.tool_ban_local_only {
            "none"
        } else {
            "auto"
        }
    }

    fn calibration_basis_for_view(
        &self,
        input: ResponsesInput,
        input_start: usize,
    ) -> PromptCalibrationBasis {
        let input_start = input_start.min(input.len());
        let schema = self.output_schema_representation();
        let output_schema_wire = match schema {
            None => CalibrationSchemaWire::Absent,
            Some(schema) => schema
                .wire
                .as_ref()
                .map_or(CalibrationSchemaWire::Unknown, |wire| {
                    CalibrationSchemaWire::Present(Arc::clone(&wire.bytes))
                }),
        };
        let local_tokens = self
            .budget_tokens_without_output_schema(input.iter().skip(input_start))
            .saturating_add(schema.map_or(0, OutputSchemaRepresentation::tokens));
        PromptCalibrationBasis {
            local_tokens,
            input,
            input_start,
            tools: self.tools.digest(),
            base_instructions: Arc::clone(&self.base_instructions),
            output_schema_wire,
            tool_choice: self.responses_tool_choice(),
            strict: self.output_schema_strict,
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

    pub fn get_formatted_input_for_request(
        &self,
        use_responses_lite: bool,
    ) -> Arc<[ResponseItem]> {
        self.formatted_contiguous_input(&self.input, use_responses_lite)
    }

    fn formatted_input(&self, source: &Arc<[ResponseItem]>, use_lite: bool) -> ResponsesInput {
        ResponsesInput::from(Arc::clone(source))
            .with_history_overrides(self.formatted_overrides(source, use_lite))
    }

    fn formatted_contiguous_input(
        &self,
        source: &Arc<[ResponseItem]>,
        use_lite: bool,
    ) -> Arc<[ResponseItem]> {
        let input = self.formatted_input(source, use_lite);
        let identity = Arc::downgrade(source);
        let contiguous = self.formatted_inputs.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().find(|entry| {
                entry.use_lite == use_lite && Weak::ptr_eq(&entry.source, &identity)
            }).map(|entry| Arc::clone(&entry.contiguous));
        contiguous.map_or_else(
            || Arc::clone(input.history()),
            |cached| Arc::clone(cached.get_or_init(|| Arc::clone(input.history()))),
        )
    }

    fn formatted_overrides(
        &self,
        source: &Arc<[ResponseItem]>,
        use_lite: bool,
    ) -> Arc<PromptItemOverrides> {
        let identity = Arc::downgrade(source);
        let matches = |entry: &&FormattedPromptInput| {
            entry.use_lite == use_lite && Weak::ptr_eq(&entry.source, &identity)
        };
        if let Some(overrides) = self.formatted_inputs.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().find(matches).map(|entry| Arc::clone(&entry.overrides))
        {
            return overrides;
        }
        // Work on the selected complete request, never borrowing a reference
        // owner from a different prompt or fallback that may not reach the model.
        let overrides = if use_lite {
            let mut overrides = self.formatted_overrides(source, false);
            for (index, original) in source.iter().enumerate() {
                let item = overrides.get(&index).map_or(original, Arc::as_ref);
                if has_image_details(item) {
                    let mut replacement = item.clone();
                    strip_image_details(std::slice::from_mut(&mut replacement));
                    Arc::make_mut(&mut overrides).insert(index, Arc::new(replacement));
                }
            }
            overrides
        } else {
            let mut overrides = repeated_bodies::deduplicate(source);
            for (index, item) in source.iter().enumerate() {
                if matches!(item, ResponseItem::Message { id: Some(id), role, .. }
                    if role == "user" && is_hook_prompt_message_id(id))
                {
                    let projected = project_hook_prompt_messages_for_model(
                        Arc::from([item.clone()]),
                    );
                    if &projected[0] != item {
                        overrides.insert(index, Arc::new(projected[0].clone()));
                    }
                }
            }
            Arc::new(overrides)
        };
        let mut cached = self.formatted_inputs.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cached.iter().find(matches) {
            return Arc::clone(&entry.overrides);
        }
        cached.retain(|entry| entry.source.strong_count() != 0);
        if cached.len() == 8 {
            cached.remove(0);
        }
        cached.push(FormattedPromptInput {
            source: identity,
            use_lite,
            overrides: Arc::clone(&overrides),
            contiguous: Arc::default(),
        });
        overrides
    }

    /// Sparse views of each distinct admission candidate, including fallbacks.
    pub fn get_formatted_admission_views(&self, use_responses_lite: bool) -> Vec<ResponsesInput> {
        self.distinct_admission_sources()
            .map(|source| self.formatted_input(source, use_responses_lite))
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

    /// Contiguous compatibility API; internal admission uses the sparse view.
    pub fn get_formatted_admission_inputs(
        &self,
        use_responses_lite: bool,
    ) -> Vec<Arc<[ResponseItem]>> {
        self.distinct_admission_sources()
            .map(|source| self.formatted_contiguous_input(source, use_responses_lite))
            .collect()
    }

    pub fn get_formatted_fallback_input_for_request(
        &self,
        use_responses_lite: bool,
    ) -> Arc<[ResponseItem]> {
        self.formatted_contiguous_input(&self.stable_context_fallback_input, use_responses_lite)
    }

    pub fn get_formatted_tool_history_fallback_input_for_request(
        &self,
        use_responses_lite: bool,
        use_stable_context_fallback: bool,
    ) -> Arc<[ResponseItem]> {
        let input = if use_stable_context_fallback {
            &self.stable_context_tool_history_fallback_input
        } else {
            &self.tool_history_fallback_input
        };
        self.formatted_contiguous_input(input, use_responses_lite)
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
        // Dispatch must resize Original before stripping detail for Lite.
        (Arc::clone(source), self.formatted_overrides(source, false))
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

/// Immutable provider format shared by prompt admission, calibration and dispatch.
#[derive(Debug)]
pub struct RequestOutputSchema {
    strict: bool,
    original: OutputSchemaRepresentation,
    alternative_strictness: OnceLock<OutputSchemaRepresentation>,
}

impl RequestOutputSchema {
    pub fn new(schema: Value, strict: bool) -> Self {
        let text = codex_api::create_text_param_for_request(None, &Some(schema), strict)
            .expect("an output schema always produces text controls");
        Self {
            strict,
            original: OutputSchemaRepresentation::new(text),
            alternative_strictness: OnceLock::new(),
        }
    }

    /// Final response format is prompt input, unlike internal tool output metadata.
    pub fn tokens(&self) -> i64 {
        self.original.tokens()
    }

    fn representation(&self, strict: bool) -> &OutputSchemaRepresentation {
        if strict == self.strict {
            &self.original
        } else {
            // Prompt strictness is independently configurable. Reuse its
            // alternate form without recanonicalizing an unchanged schema.
            self.alternative_strictness.get_or_init(|| {
                let mut text = self.original.text.clone();
                if let Some(format) = &mut text.format {
                    format.strict = strict;
                }
                OutputSchemaRepresentation::new(text)
            })
        }
    }
}

#[derive(Debug)]
struct OutputSchemaRepresentation {
    text: TextControls,
    wire: Option<MeasuredOutputSchemaWire>,
}

#[derive(Debug)]
struct MeasuredOutputSchemaWire {
    bytes: Arc<[u8]>,
    digest: [u8; 32],
    tokens: i64,
}

impl OutputSchemaRepresentation {
    fn new(text: TextControls) -> Self {
        let wire = serde_json::to_vec(&text).ok().map(|bytes| MeasuredOutputSchemaWire {
            digest: Sha256::digest(&bytes).into(),
            tokens: i64::try_from(bytes.len().div_ceil(4)).unwrap_or(i64::MAX),
            bytes: bytes.into(),
        });
        Self { text, wire }
    }

    fn tokens(&self) -> i64 {
        self.wire.as_ref().map_or(0, |wire| wire.tokens)
    }

    fn identity(&self) -> serde_json::Result<[u8; 32]> {
        match &self.wire {
            Some(wire) => Ok(wire.digest),
            // Keep calibration fail-open but retain the dispatch error path.
            None => serde_json::to_vec(&self.text).map(|bytes| Sha256::digest(bytes).into()),
        }
    }
}

/// Final response format is prompt input, unlike internal tool output metadata.
pub fn output_schema_tokens(schema: Option<&Value>, strict: bool) -> i64 {
    schema.map_or(0, |schema| RequestOutputSchema::new(schema.clone(), strict).tokens())
}

#[derive(Clone, Debug)]
enum CalibrationSchemaWire {
    Absent,
    Unknown,
    Present(Arc<[u8]>),
}

impl CalibrationSchemaWire {
    fn matches(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Absent, Self::Absent) => true,
            (Self::Present(current), Self::Present(previous)) => {
                Arc::ptr_eq(current, previous) || current == previous
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PromptCalibrationBasis {
    pub local_tokens: i64,
    input: ResponsesInput,
    input_start: usize,
    tools: [u8; 32],
    base_instructions: Arc<str>,
    output_schema_wire: CalibrationSchemaWire,
    tool_choice: &'static str,
    strict: bool,
}

impl PromptCalibrationBasis {
    pub fn extends(&self, previous: &Self) -> bool {
        let observe = std::env::var_os("CODEX_KDR_COMPACTION_BUDGET_OBSERVE").as_deref()
            == Some(std::ffi::OsStr::new("1"));
        let tools_match = self.tools == previous.tools;
        let instructions_match = (observe || tools_match)
            && self.base_instructions == previous.base_instructions;
        // Equivalent schema syntax uses one basis, but a changed output
        // property order is provider-visible. Unknown wire state cannot match.
        let schema_matches = (observe || (tools_match && instructions_match))
            && self.output_schema_wire.matches(&previous.output_schema_wire);
        let strict_matches = self.strict == previous.strict;
        let tool_choice_matches = self.tool_choice == previous.tool_choice;
        let settings_match = tools_match
            && instructions_match
            && schema_matches
            && strict_matches
            && tool_choice_matches;
        let previous_len = previous.input.len() - previous.input_start;
        let prefix_matches = (observe || settings_match)
            && self.input.len() - self.input_start >= previous_len
            && self.input.iter().skip(self.input_start).take(previous_len)
                .eq(previous.input.iter().skip(previous.input_start));
        if observe {
            // KDR reads the exact prefixed JSON line from stderr.
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr().lock(), "kdr_compaction_budget {}", serde_json::json!({
                "phase": "calibration_extension", "tools": tools_match,
                "instructions": instructions_match,
                "schema": schema_matches, "strict": strict_matches,
                "tool_choice": tool_choice_matches,
                "prefix": prefix_matches,
                "input_items": self.input.len() - self.input_start,
                "previous_items": previous.input.len() - previous.input_start,
            }));
        }
        settings_match && prefix_matches
    }
}

fn has_image_details(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { content, .. } => content.iter().any(|content_item| {
            matches!(
                content_item,
                ContentItem::InputImage {
                    detail: Some(_),
                    ..
                }
            )
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|content| {
                content.iter().any(|content_item| {
                    matches!(
                        content_item,
                        FunctionCallOutputContentItem::InputImage {
                            detail: Some(_),
                            ..
                        }
                    )
                })
            })
        }
        _ => false,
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
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::ContextCompaction { .. }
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
