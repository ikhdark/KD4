//! Reports a user prompt without leaking its text to traces.

use codex_protocol::user_input::UserInput;

use crate::events::emission::log_event;
use crate::events::emission::trace_event;
use super::SessionTelemetry;

#[derive(Debug, PartialEq, Eq)]
struct UserPromptSummary {
    prompt: Option<String>,
    prompt_length: usize,
    text_input_count: usize,
    image_input_count: usize,
    local_image_input_count: usize,
}

fn summarize_user_prompt(items: &[UserInput], include_prompt: bool) -> UserPromptSummary {
    let mut summary = UserPromptSummary {
        prompt: include_prompt.then(|| {
            let bytes = items
                .iter()
                .filter_map(|item| match item {
                    UserInput::Text { text, .. } => Some(text.len()),
                    _ => None,
                })
                .sum();
            String::with_capacity(bytes)
        }),
        prompt_length: 0,
        text_input_count: 0,
        image_input_count: 0,
        local_image_input_count: 0,
    };

    for item in items {
        match item {
            UserInput::Text { text, .. } => {
                summary.prompt_length += text.chars().count();
                summary.text_input_count += 1;
                if let Some(prompt) = &mut summary.prompt {
                    prompt.push_str(text);
                }
            }
            UserInput::Image { .. } => summary.image_input_count += 1,
            UserInput::LocalImage { .. } => summary.local_image_input_count += 1,
            _ => {}
        }
    }

    summary
}

impl SessionTelemetry {
    pub fn user_prompt(&self, items: &[UserInput]) {
        let log_enabled = self.model_attempt_logging_enabled();
        if !log_enabled
            && !tracing::enabled!(
                target: crate::targets::OTEL_TRACE_SAFE_TARGET,
                tracing::Level::INFO
            )
        {
            return;
        }
        let summary = summarize_user_prompt(items, self.metadata.log_user_prompts && log_enabled);
        let prompt_to_log = summary.prompt.as_deref().unwrap_or("[REDACTED]");

        log_event!(
            self,
            event.name = "codex.user_prompt",
            prompt_length = %summary.prompt_length,
            prompt = %prompt_to_log,
        );
        trace_event!(
            self,
            event.name = "codex.user_prompt",
            prompt_length = %summary.prompt_length,
            text_input_count = summary.text_input_count as i64,
            image_input_count = summary.image_input_count as i64,
            local_image_input_count = summary.local_image_input_count as i64,
        );
    }
}
