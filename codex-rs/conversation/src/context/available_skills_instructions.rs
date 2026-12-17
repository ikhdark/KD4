use codex_core_skills::AvailableSkills;
use codex_core_skills::SKILLS_HOW_TO_USE;
use codex_core_skills::render_available_skills_body;
use codex_core_skills::rendered_skill_line_name;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::SKILLS_INSTRUCTIONS_OPEN_TAG;

use super::ContextualUserFragment;

pub const SKILLS_USAGE_INSTRUCTIONS_OPEN_TAG: &str = "<skills_usage_instructions>";
const SKILLS_USAGE_INSTRUCTIONS_CLOSE_TAG: &str = "</skills_usage_instructions>";
const MAX_SKILL_INDEX_BYTES: usize = 2048;

/// Model-context fragment describing the skills available to Codex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableSkillsInstructions {
    body: String,
}

impl AvailableSkillsInstructions {
    /// Creates a skills context fragment from pre-rendered catalog lines.
    pub fn from_skill_lines(skill_lines: Vec<String>) -> Self {
        Self { body: render_available_skills_body(&skill_lines) }
    }

    /// Names only: this sits in every request's shared prefix, and a visible index answers
    /// "does a skill apply?" without a catalog probe on every task.
    pub fn from_available_skills(available_skills: &AvailableSkills) -> Self {
        Self::with_omission_count(available_skills).0
    }

    pub fn with_omission_count(available_skills: &AvailableSkills) -> (Self, usize) {
        let mut index = String::new();
        let mut name_checkpoints = Vec::new();
        let mut unlisted = available_skills.report.omitted_count;
        for name in available_skills
            .skill_lines
            .iter()
            .filter_map(|line| rendered_skill_line_name(line))
        {
            let separator = if index.is_empty() { "" } else { ", " };
            if name.len().saturating_add(separator.len()) > MAX_SKILL_INDEX_BYTES - index.len()
            {
                unlisted += 1;
                continue;
            }
            name_checkpoints.push(index.len());
            index.push_str(separator);
            index.push_str(name);
        }
        while unlisted > 0 {
            let separator = if index.is_empty() { "" } else { ", and " };
            let footer = format!("{separator}{unlisted} more in skill:catalog");
            if footer.len() <= MAX_SKILL_INDEX_BYTES - index.len() {
                index.push_str(&footer);
                break;
            }
            // Keep the whole-name prefix and leave room for the actual omission count.
            let Some(checkpoint) = name_checkpoints.pop() else {
                unreachable!("the footer fits on its own");
            };
            index.truncate(checkpoint);
            unlisted += 1;
        }
        let instructions = Self {
            body: format!(
                "\n## Skills\nAvailable: {index}.\nBefore acting, read each user-named or clearly applicable skill in full with read_file(path=\"skill:<name>\"). For ambiguous names or incomplete discovery use an exact locator. Search read_file(path=\"skill:catalog\", selectors=[{{kind:\"search\", query:\"<keyword>\"}}]) only to resolve such a locator or a requested capability not covered by the index. Use provider-specific discovery for other skill sources.\n"
            ),
        };
        (instructions, unlisted)
    }
}

/// Singleton model-context fragment describing how to load and apply skills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillsUsageInstructions;

impl ContextualUserFragment for SkillsUsageInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (
            SKILLS_USAGE_INSTRUCTIONS_OPEN_TAG,
            SKILLS_USAGE_INSTRUCTIONS_CLOSE_TAG,
        )
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(format!("\n## How to use skills\n{SKILLS_HOW_TO_USE}\n"))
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
        (SKILLS_INSTRUCTIONS_OPEN_TAG, SKILLS_INSTRUCTIONS_CLOSE_TAG)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.body)
    }
}

