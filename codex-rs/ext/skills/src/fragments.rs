use codex_core_skills::injection::SkillInjection;
use codex_core_skills::render_available_skills_body;
use codex_core_skills::skill_instruction_role;
use codex_extension_api::ContextualUserFragment;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG;
use codex_protocol::protocol::SkillScope;

use crate::catalog::SkillCatalogEntry;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AvailableSkillsInstructions {
    skill_lines: Vec<String>,
}

impl AvailableSkillsInstructions {
    pub(crate) fn from_skill_lines(skill_lines: Vec<String>) -> Self {
        Self { skill_lines }
    }
}

impl ContextualUserFragment for AvailableSkillsInstructions {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (
            EXTENSION_SKILLS_INSTRUCTIONS_OPEN_TAG,
            EXTENSION_SKILLS_INSTRUCTIONS_CLOSE_TAG,
        )
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(render_available_skills_body(&self.skill_lines))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SkillInstructions {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) contents: String,
    pub(crate) source_scope: Option<SkillScope>,
}

impl SkillInstructions {
    pub(crate) fn for_entry(entry: &SkillCatalogEntry, contents: String) -> Self {
        Self {
            name: entry.name.clone(),
            path: entry.main_prompt.as_str().to_string(),
            contents,
            source_scope: entry.source_scope,
        }
    }

    pub(crate) fn failure_contents(message: &str) -> String {
        format!("Instructions were not loaded. {message}")
    }

    pub(crate) fn rendered_len(&self) -> usize {
        Self::rendered_len_parts(&self.name, &self.path, &self.contents, self.source_scope)
    }

    pub(crate) fn rendered_len_parts(
        name: &str,
        path: &str,
        contents: &str,
        scope: Option<SkillScope>,
    ) -> usize {
        struct Counter(usize);
        impl std::fmt::Write for Counter {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.0 = self.0.saturating_add(text.len());
                Ok(())
            }
        }
        let (start, end) = Self::type_markers();
        let mut counter = Counter(start.len() + end.len());
        let _ = SkillInjection::write_body(&mut counter, name, path, contents, scope, None);
        counter.0
    }
}

impl ContextualUserFragment for SkillInstructions {
    fn role(&self) -> &'static str {
        self.source_scope
            .map(skill_instruction_role)
            .unwrap_or("user")
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        SkillInjection::type_markers()
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let mut body = String::new();
        let _ = SkillInjection::write_body(
            &mut body,
            &self.name,
            &self.path,
            &self.contents,
            self.source_scope,
            None,
        );
        std::borrow::Cow::Owned(body)
    }
}
