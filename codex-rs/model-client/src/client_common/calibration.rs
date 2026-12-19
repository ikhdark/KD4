//! Shared output schema wire representation and prompt calibration basis.

use std::sync::Arc;
use std::sync::OnceLock;

use codex_api::ResponsesInput;
use codex_api::TextControls;
use codex_protocol::config_types::Verbosity;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use super::Prompt;
use crate::client::websocket_history_items_match;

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

    pub fn estimate_history_item_tokens(&self, item: &ResponseItem) -> i64 {
        self.replay_snapshot.as_ref().map_or_else(
            || codex_conversation::context_manager::estimate_item_token_count(item),
            |snapshot| snapshot.estimate_history_item_tokens(item),
        )
    }

    fn budget_tokens_without_output_schema<'a>(
        &self,
        input: impl Iterator<Item = &'a ResponseItem>,
    ) -> i64 {
        let history = input
            .map(|item| self.estimate_history_item_tokens(item))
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
    ) -> PromptCalibrationBasis {
        self.calibration_basis_for_provider_view(input.into(), input_start)
    }

    pub fn calibration_basis_for_provider_view(
        &self,
        mut input: ResponsesInput,
        input_start: usize,
    ) -> PromptCalibrationBasis {
        input.rewrite_items(|item| {
            let strip_id = item.id().is_some_and(|id| {
                !id.is_prefixed() || (id.len() > 64 && id.chars().take(65).count() > 64)
            });
            if !strip_id {
                return None;
            }
            let mut replacement = item.clone();
            replacement.set_id(None);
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
            .unwrap_or_else(|| unreachable!("an output schema always produces text controls"));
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
        let tools_match = self.tools == previous.tools;
        let instructions_match = tools_match
            && self.base_instructions == previous.base_instructions;
        // Equivalent schema syntax uses one basis, but a changed output
        // property order is provider-visible. Unknown wire state cannot match.
        let schema_matches = tools_match
            && instructions_match
            && self.output_schema_wire.matches(&previous.output_schema_wire);
        let strict_matches = self.strict == previous.strict;
        let tool_choice_matches = self.tool_choice == previous.tool_choice;
        let settings_match = tools_match
            && instructions_match
            && schema_matches
            && strict_matches
            && tool_choice_matches;
        let previous_len = previous.input.len() - previous.input_start;
        let prefix_matches = settings_match
            && self.input.len() - self.input_start >= previous_len
            && previous
                .input
                .iter()
                .skip(previous.input_start)
                .zip(self.input.iter().skip(self.input_start))
                .all(|(previous, current)| websocket_history_items_match(previous, current));
        settings_match && prefix_matches
    }
}
