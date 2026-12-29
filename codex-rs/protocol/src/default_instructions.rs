use std::sync::Arc;
use std::sync::OnceLock;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

mod embedded_policy;

pub const BASE_INSTRUCTIONS_DEFAULT: &str = crate::compiled_base_policy!();
/// The compiled policy with the checkpoint reference of each part.
pub const BASE_POLICY_REFERENCES: &str = crate::compiled_base_policy!(@render references);

/// The compiled default instructions, one allocation for the whole process.
pub fn default_base_instructions_shared() -> Arc<str> {
    static DEFAULT: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(DEFAULT.get_or_init(|| Arc::from(BASE_INSTRUCTIONS_DEFAULT.trim())))
}

/// Base instructions for the model in a thread. Corresponds to the `instructions` field in the ResponsesAPI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(rename = "base_instructions", rename_all = "snake_case")]
pub struct BaseInstructions {
    pub text: String,
}

impl Default for BaseInstructions {
    fn default() -> Self {
        Self {
            text: default_base_instructions_shared().to_string(),
        }
    }
}
