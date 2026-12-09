//! Fixed provider identity and transport policy for ChatGPT Codex Responses.

use std::time::Duration;

pub const OPENAI_PROVIDER_ID: &str = "openai";
pub const OPENAI_PROVIDER_NAME: &str = "OpenAI";
pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

pub const REQUEST_MAX_RETRIES: u64 = 4;
pub const STREAM_MAX_RETRIES: u64 = 5;
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const WEBSOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
