//! Keep submitted document bytes, not a later observation of a mutable path.
use super::*;
use codex_protocol::user_input::{MAX_USER_ATTACHMENT_BYTES, MAX_USER_INPUT_TEXT_CHARS};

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
            return Err(CodexErr::InvalidRequest("Attachment locators exceed context budget; split the document set".into()));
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
            let source = "context:user_attachment";
            let id = if let Some(id) = self.reusable_protected_tool_artifact(
                source, canonical.exact_bytes, &canonical.sha256,
            ).await {
                id
            } else {
                let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
                    self.codex_home().await.as_path(), &self.thread_id().to_string(), canonical,
                ).await;
                let id = artifact.artifact_id().filter(|_| artifact.complete
                    && artifact.retained_bytes == canonical.exact_bytes
                    && artifact.unavailable_ranges.is_empty())
                    .ok_or_else(|| CodexErr::Fatal("Attachment not retained in full; input not admitted".into()))?;
                self.try_register_tool_artifact_origin(
                    id.clone(), source.into(), canonical.exact_bytes, canonical.sha256.clone(),
                ).await?;
                id
            };
            let UserInput::LocalPath { content, .. } = &mut input[*index] else { unreachable!() };
            *content = codex_protocol::models::attachment_locator(&id, canonical.exact_bytes, &canonical.sha256);
        }
        if !codex_protocol::models::local_path_context_fits(&input) {
            return Err(CodexErr::InvalidRequest("Attachment locators exceed context budget; split the document set".into()));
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
