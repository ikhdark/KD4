use super::ContextualUserFragment;
use super::escape_fragment_delimiters;

pub(crate) const INSTRUCTIONS_BODY_TAG: &str = "<INSTRUCTIONS>";
pub(crate) const INSTRUCTIONS_BODY_OPEN: &str = "<INSTRUCTIONS>\n";

#[derive(Debug, Clone, PartialEq)]
pub struct UserInstructions {
    pub directory: Option<String>,
    pub text: String,
}

impl ContextualUserFragment for UserInstructions {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (Self::OPEN_MARKER, Self::CLOSE_MARKER)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let directory = self
            .directory
            .as_ref()
            .map(|directory| format!(" for {}", escape_instruction_delimiters(directory)))
            .unwrap_or_default();
        std::borrow::Cow::Owned(format!(
            "{directory}\n\n{INSTRUCTIONS_BODY_OPEN}{}\n",
            escape_instruction_delimiters(&self.text),
        ))
    }
}

impl UserInstructions {
    pub const OPEN_MARKER: &str = codex_context_fragments::user_context::INSTRUCTIONS.0;
    pub const CLOSE_MARKER: &str = codex_context_fragments::user_context::INSTRUCTIONS.1;
    pub(crate) const LEGACY_OBSERVATION_BODY: &str =
        "<INSTRUCTIONS>\nThe previously provided instruction body is unchanged.\n</INSTRUCTIONS>";

    /// Exact body size after the same delimiter encoding used by `render`.
    pub fn escaped_text_len(text: &str) -> usize {
        INSTRUCTION_DELIMITERS.iter().fold(text.len(), |len, tag| {
            len.saturating_add(text.matches(tag).count().saturating_mul(6))
        })
    }
}

fn escape_instruction_delimiters(text: &str) -> String {
    escape_fragment_delimiters(text, INSTRUCTION_DELIMITERS)
}

const INSTRUCTION_DELIMITERS: &[&str] = &[
    INSTRUCTIONS_BODY_TAG,
    UserInstructions::CLOSE_MARKER,
    "<AGENTS_MD_OBSERVATION>",
    "</AGENTS_MD_OBSERVATION>",
];
