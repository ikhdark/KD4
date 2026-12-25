//! Owns the authentication mode reported on the wire.

use codex_protocol::auth::AuthMode as CoreAuthMode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use strum_macros::Display;
use ts_rs::TS;

/// Authentication mode for the Codex backend.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Display, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// ChatGPT OAuth managed by Codex (tokens persisted and refreshed by Codex).
    #[strum(serialize = "chatgpt")]
    Chatgpt,
}

impl From<CoreAuthMode> for AuthMode {
    fn from(value: CoreAuthMode) -> Self {
        match value {
            CoreAuthMode::Chatgpt => Self::Chatgpt,
        }
    }
}

impl From<AuthMode> for CoreAuthMode {
    fn from(value: AuthMode) -> Self {
        match value {
            AuthMode::Chatgpt => Self::Chatgpt,
        }
    }
}
