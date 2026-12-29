//! Shared output schema wire representation and prompt calibration basis.

use std::sync::Arc;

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
    pub(crate) fn request_output_schema_identity(&self) -> serde_json::Result<Option<[u8; 32]>> {
        self.output_schema
            .as_deref()
            .map(RequestOutputSchema::identity)
            .transpose()
    }

    pub(crate) fn request_text_controls(&self, verbosity: Option<Verbosity>) -> Option<TextControls> {
        let verbosity = verbosity.map(Into::into);
        let format = self
            .output_schema
            .as_deref()
            .and_then(|schema| schema.text.format.clone());
        (verbosity.is_some() || format.is_some()).then_some(TextControls { verbosity, format })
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

    /// Match request preparation's item-identity policy without changing content.
    pub fn calibration_basis_for_provider(
        &self,
        input: Arc<[ResponseItem]>,
    ) -> PromptCalibrationBasis {
        self.calibration_basis_for_provider_view(input.into())
    }

    pub fn calibration_basis_for_provider_view(
        &self,
        mut input: ResponsesInput,
    ) -> PromptCalibrationBasis {
        input.rewrite_items(|item| {
            if !crate::client::omit_response_item_id_from_wire(item) {
                return None;
            }
            let mut replacement = item.clone();
            replacement.set_id(None);
            Some(replacement)
        });
        let schema = self.output_schema.as_deref();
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
            .budget_tokens_without_output_schema(input.iter())
            .saturating_add(schema.map_or(0, RequestOutputSchema::tokens));
        PromptCalibrationBasis {
            local_tokens,
            input,
            tools: self.tools.digest(),
            base_instructions: Arc::clone(&self.base_instructions),
            output_schema_wire,
            tool_choice: self.responses_tool_choice(),
        }
    }
}

/// Immutable provider format shared by prompt admission, calibration and dispatch.
#[derive(Debug)]
pub struct RequestOutputSchema {
    text: TextControls,
    wire: Option<MeasuredOutputSchemaWire>,
}

#[derive(Debug)]
struct MeasuredOutputSchemaWire {
    bytes: Arc<[u8]>,
    digest: [u8; 32],
    tokens: i64,
}

impl RequestOutputSchema {
    pub fn new(schema: Value) -> Self {
        let text = codex_api::output_schema_text(schema);
        let wire = serde_json::to_vec(&text).ok().map(|bytes| MeasuredOutputSchemaWire {
            digest: Sha256::digest(&bytes).into(),
            tokens: i64::try_from(bytes.len().div_ceil(4)).unwrap_or(i64::MAX),
            bytes: bytes.into(),
        });
        Self { text, wire }
    }

    /// Final response format is prompt input, unlike internal tool output metadata.
    pub fn tokens(&self) -> i64 {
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
    tools: [u8; 32],
    base_instructions: Arc<str>,
    output_schema_wire: CalibrationSchemaWire,
    tool_choice: &'static str,
}

impl PromptCalibrationBasis {
    pub fn extends(&self, previous: &Self) -> bool {
        // Equivalent schema syntax uses one basis, but a changed output
        // property order is provider-visible. Unknown wire state cannot match.
        self.tools == previous.tools
            && self.base_instructions == previous.base_instructions
            && self.output_schema_wire.matches(&previous.output_schema_wire)
            && self.tool_choice == previous.tool_choice
            && self.input.len() >= previous.input.len()
            && previous
                .input
                .iter()
                .zip(self.input.iter())
                .all(|(previous, current)| websocket_history_items_match(previous, current))
    }
}
