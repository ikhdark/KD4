//! Expresses a text budget in tokens or bytes.

use std::ops::Mul;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "mode", content = "limit", rename_all = "snake_case")]
pub enum TruncationPolicy {
    Bytes(usize),
    Tokens(usize),
}

impl From<crate::openai_models::TruncationPolicyConfig> for TruncationPolicy {
    fn from(config: crate::openai_models::TruncationPolicyConfig) -> Self {
        let limit = usize::try_from(config.limit.max(0)).unwrap_or(usize::MAX);
        match config.mode {
            crate::openai_models::TruncationMode::Bytes => Self::Bytes(limit),
            crate::openai_models::TruncationMode::Tokens => Self::Tokens(limit),
        }
    }
}

impl TruncationPolicy {
    pub fn truncate_text(&self, content: &str) -> String {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                codex_utils_string::truncate_middle_chars(content, *bytes)
            }
            TruncationPolicy::Tokens(tokens) => {
                codex_utils_string::truncate_middle_with_token_budget(content, *tokens).0
            }
        }
    }

    pub fn token_budget(&self) -> usize {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                usize::try_from(codex_utils_string::approx_tokens_from_byte_count(*bytes))
                    .unwrap_or(usize::MAX)
            }
            TruncationPolicy::Tokens(tokens) => *tokens,
        }
    }

    pub fn byte_budget(&self) -> usize {
        match self {
            TruncationPolicy::Bytes(bytes) => *bytes,
            TruncationPolicy::Tokens(tokens) => {
                codex_utils_string::approx_bytes_for_tokens(*tokens)
            }
        }
    }
}

impl Mul<f64> for TruncationPolicy {
    type Output = Self;

    fn mul(self, multiplier: f64) -> Self::Output {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                TruncationPolicy::Bytes((bytes as f64 * multiplier).ceil() as usize)
            }
            TruncationPolicy::Tokens(tokens) => {
                TruncationPolicy::Tokens((tokens as f64 * multiplier).ceil() as usize)
            }
        }
    }
}
