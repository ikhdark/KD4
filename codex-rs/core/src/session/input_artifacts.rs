//! Keep submitted document bytes, not a later observation of a mutable path.
use super::*;
use crate::session::tool_artifacts::ExactSourceError;
use codex_protocol::models::LOCAL_PATH_CONTEXT_EXCEEDED;
use codex_protocol::user_input::{MAX_USER_ATTACHMENT_BYTES, MAX_USER_INPUT_TEXT_CHARS};

/// Kept at each end of a text that does not fit, where a paste says what it is about.
const TEXT_EDGE_BYTES: usize = 8_000;
const TEXT_PAGE_BYTES: usize = 32_000;
const TEXT_LEFT_OUT: &str = "of the user's message are left out here, because it is too long for the context window. They belong to the message. This call reads them, in parts:";

/// Indexes of the longest texts, until the others leave room for the rest of the prompt.
fn texts_that_do_not_fit(turn: &TurnContext, input: &[UserInput]) -> Vec<usize> {
    let limits = [turn.model_info.auto_compact_token_limit(), turn.model_context_window()];
    let Some(tokens) = limits.into_iter().flatten().min() else {
        return Vec::new();
    };
    let limit = codex_utils_string::approx_bytes_for_tokens(usize::try_from(tokens / 4 * 3).unwrap_or(0));
    let mut texts = input.iter().enumerate().filter_map(|(index, item)| match item {
        UserInput::Text { text, .. } => Some((text.len(), index)),
        _ => None,
    }).collect::<Vec<_>>();
    texts.sort_unstable_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    let mut total = texts.iter().map(|(bytes, _)| bytes).sum::<usize>();
    texts.into_iter().take_while(|(bytes, _)| {
        let too_long = total > limit && *bytes > 2 * TEXT_EDGE_BYTES;
        total -= bytes;
        too_long
    }).map(|(_, index)| index).collect()
}

/// The ends of `text` around the call that reads the rest from `artifact_id`.
fn shortened_text(text: &str, artifact_id: &str) -> String {
    let start = text.floor_char_boundary(TEXT_EDGE_BYTES);
    let end = text.ceil_char_boundary(text.len() - TEXT_EDGE_BYTES);
    let mut recipe = codex_tool_artifacts::recovery_recipe(
        artifact_id, [serde_json::json!({"kind": "bytes", "start": start, "end": end})],
    );
    recipe["arguments"]["max_bytes"] = serde_json::json!(TEXT_PAGE_BYTES);
    format!("{}\n[{} bytes {TEXT_LEFT_OUT} {recipe}]\n{}", &text[..start], end - start, &text[end..])
}

impl Session {
    pub(super) fn validate_attachments(input: &[UserInput]) -> CodexResult<bool> {
        let bytes = input.iter().fold(0usize, |n, item| match item {
            UserInput::LocalPath { content, .. } => n.saturating_add(content.len()),
            _ => n,
        });
        if bytes == 0 && !input.iter().any(|item| matches!(item, UserInput::LocalPath { .. })) {
            return Ok(false);
        }
        let chars = input.iter().map(|item| match item {
            UserInput::LocalPath { content, .. } => content.chars().count(),
            UserInput::Text { text, .. } => text.chars().count(),
            _ => 0,
        }).sum::<usize>();
        if chars <= MAX_USER_INPUT_TEXT_CHARS && codex_protocol::models::local_path_context_fits(input) {
            return Ok(false);
        }
        if bytes > MAX_USER_ATTACHMENT_BYTES {
            return Err(CodexErr::InvalidRequest("Attachment byte budget exceeded".into()));
        }
        if input.iter().filter_map(|item| match item {
            UserInput::Text { text, .. } => Some(text.chars().count()),
            _ => None,
        }).sum::<usize>() > MAX_USER_INPUT_TEXT_CHARS {
            return Err(CodexErr::InvalidRequest("Instruction character budget exceeded".into()));
        }
        if !codex_protocol::models::attachment_locators_fit(input.iter().filter_map(|item| match item {
            UserInput::LocalPath { path, content } => Some((path.as_path(), content.len())),
            _ => None,
        })) {
            return Err(CodexErr::InvalidRequest(LOCAL_PATH_CONTEXT_EXCEEDED.into()));
        }
        Ok(true)
    }

    // Keep raw input in the private pending receipt until the hook accepts it
    // and any pre-input checkpoint has committed. Only project at recording.
    pub(crate) async fn preserve_input_attachments(
        &self,
        mut input: Vec<UserInput>,
    ) -> CodexResult<Vec<UserInput>> {
        if !Self::validate_attachments(&input)? {
            return Ok(input);
        }
        let mut originals = Vec::new();
        for (index, item) in input.iter_mut().enumerate() {
            let UserInput::LocalPath { content, .. } = item else { continue };
            if content.is_empty() {
                continue;
            }
            let original = std::mem::take(content);
            let canonical = tokio::task::spawn_blocking(move || {
                codex_tools::CanonicalToolResult::text(original)
            }).await.map_err(|error| CodexErr::Fatal(error.to_string()))?;
            originals.push((index, canonical));
        }
        // Reserve all locators first. Never silently replace a recovery handle with
        // a path-only omission marker. The original submission was fingerprinted
        // before this projection, so replay is independent of allocated IDs.
        for (index, canonical) in &originals {
            let id = self.retain_exact_source("context:user_attachment", canonical).await
                .map_err(|error| match error {
                    ExactSourceError::Incomplete(_) => CodexErr::Fatal("Attachment not retained in full; input not admitted".into()),
                    ExactSourceError::Registration(error) => error,
                })?;
            let UserInput::LocalPath { content, .. } = &mut input[*index] else { unreachable!() };
            *content = codex_protocol::models::attachment_locator(&id, canonical.exact_bytes, &canonical.sha256);
        }
        if !codex_protocol::models::local_path_context_fits(&input) {
            return Err(CodexErr::InvalidRequest(LOCAL_PATH_CONTEXT_EXCEEDED.into()));
        }
        let mut previews = Vec::with_capacity(originals.len());
        for (index, canonical) in &originals {
            let original = std::str::from_utf8(&canonical.bytes)
                .map_err(|_| CodexErr::Fatal("Invalid attachment encoding".into()))?;
            previews.push((*index, original));
        }
        Self::add_attachment_previews(&mut input, previews);
        self.flush_tool_history_persistence().await?;
        Ok(input)
    }

    /// What the model gets for input with a text that cannot fit its window. `None` leaves the
    /// input as it is. The transcript of the client always keeps the whole text.
    pub(super) async fn shorten_oversized_text(
        &self,
        turn: &TurnContext,
        input: &[UserInput],
    ) -> CodexResult<Option<Vec<UserInput>>> {
        let oversized = texts_that_do_not_fit(turn, input);
        if oversized.is_empty() {
            return Ok(None);
        }
        let mut input = input.to_vec();
        for index in oversized {
            let UserInput::Text { text, text_elements } = &mut input[index] else { unreachable!() };
            let original = text.clone();
            let canonical = tokio::task::spawn_blocking(move || codex_tools::CanonicalToolResult::text(original))
                .await.map_err(|error| CodexErr::Fatal(error.to_string()))?;
            match self.retain_exact_source("context:user_input", &canonical).await {
                Ok(id) => {
                    *text = shortened_text(text, &id);
                    text_elements.clear();
                }
                // The whole text stays, and the size check of the turn decides.
                Err(_) => return Ok(None),
            }
        }
        self.flush_tool_history_persistence().await?;
        Ok(Some(input))
    }

    pub(super) fn estimate_shortened_text(turn: &TurnContext, input: &mut [UserInput]) {
        for index in texts_that_do_not_fit(turn, input) {
            if let UserInput::Text { text, .. } = &mut input[index] {
                *text = shortened_text(text, &uuid::Uuid::nil().to_string());
            }
        }
    }

    pub(super) fn estimate_attachment_projection(input: &mut [UserInput]) {
        if !matches!(Self::validate_attachments(input), Ok(true)) {
            return;
        }
        let mut originals = Vec::new();
        for (index, item) in input.iter_mut().enumerate() {
            if let UserInput::LocalPath { content, .. } = item && !content.is_empty() {
                let placeholder = codex_protocol::models::attachment_locator_estimate(content.len());
                originals.push((index, std::mem::replace(content, placeholder)));
            }
        }
        Self::add_attachment_previews(input, originals.iter().map(|(i, text)| (*i, text.as_str())).collect());
    }

    fn add_attachment_previews(input: &mut [UserInput], originals: Vec<(usize, &str)>) {
        let share = 4000 / originals.len().max(1);
        for (index, original) in originals {
            let UserInput::LocalPath { content, .. } = &mut input[index] else { unreachable!() };
            let end = original.floor_char_boundary(share.min(original.len()));
            let start = original.ceil_char_boundary(original.len().saturating_sub(share)).max(end);
            let n = content.len();
            content.push_str(&format!("\n{}\n[{} bytes omitted]\n{}", &original[..end], start - end, &original[start..]));
            if !codex_protocol::models::local_path_context_fits(input) {
                let UserInput::LocalPath { content, .. } = &mut input[index] else { unreachable!() };
                content.truncate(n);
            }
        }
    }
}
