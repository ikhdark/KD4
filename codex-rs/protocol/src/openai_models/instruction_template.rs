//! Renders a model's instruction template with a personality.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::config_types::Personality;
use super::ModelInfo;

pub const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";

impl ModelInfo {
    pub fn supports_personality(&self) -> bool {
        self.model_messages
            .as_ref()
            .is_some_and(ModelMessages::supports_personality)
    }

    /// Render an authored template without falling back to the base instructions.
    /// `None` selects the catalog default; `Some(Personality::None)` removes the style.
    pub fn render_instructions_template(&self, personality: Option<Personality>) -> Option<String> {
        let messages = self.model_messages.as_ref()?;
        let template = messages.instructions_template.as_ref()?;
        let style = messages.personality_message(personality).unwrap_or_default();
        Some(template.replace(PERSONALITY_PLACEHOLDER, style))
    }
}

/// A strongly-typed template for assembling model instructions and developer messages. If
/// instructions_* is populated and valid, it will override base_instructions.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelMessages {
    pub instructions_template: Option<String>,
    pub instructions_variables: Option<ModelInstructionsVariables>,
    pub approvals: Option<ApprovalMessages>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ApprovalMessages {
    pub on_request: Option<String>,
}

impl ModelMessages {
    fn has_personality_placeholder(&self) -> bool {
        self.instructions_template
            .as_ref()
            .map(|spec| spec.contains(PERSONALITY_PLACEHOLDER))
            .unwrap_or(false)
    }

    pub(super) fn supports_personality(&self) -> bool {
        self.has_personality_placeholder()
            && self
                .instructions_variables
                .as_ref()
                .is_some_and(ModelInstructionsVariables::is_complete)
    }

    pub fn get_personality_message(&self, personality: Option<Personality>) -> Option<String> {
        self.personality_message(personality).map(str::to_owned)
    }

    fn personality_message(&self, personality: Option<Personality>) -> Option<&str> {
        self.instructions_variables
            .as_ref()
            .and_then(|variables| variables.personality_message(personality))
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelInstructionsVariables {
    pub personality_default: Option<String>,
    pub personality_friendly: Option<String>,
    pub personality_pragmatic: Option<String>,
}

impl ModelInstructionsVariables {
    pub fn is_complete(&self) -> bool {
        self.personality_default.is_some()
            && self.personality_friendly.is_some()
            && self.personality_pragmatic.is_some()
    }

    pub fn get_personality_message(&self, personality: Option<Personality>) -> Option<String> {
        self.personality_message(personality).map(str::to_owned)
    }

    fn personality_message(&self, personality: Option<Personality>) -> Option<&str> {
        match personality {
            Some(Personality::None) => Some(""),
            Some(Personality::Friendly) => self.personality_friendly.as_deref(),
            Some(Personality::Pragmatic) => self.personality_pragmatic.as_deref(),
            None => self.personality_default.as_deref(),
        }
    }
}
