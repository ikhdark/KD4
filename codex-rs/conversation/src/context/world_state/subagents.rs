use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::ContextualUserFragment;
use crate::context::environment_context::push_xml_escaped_text;

const HEADING: &str = "\nCurrent subagents (replaces previous subagent lists):\n";
const CLOSING_NEWLINE: &str = "\n";
const OMISSION_NOTICE: &str = "Additional subagents omitted; use the list operation of agent_team for current details.";

/// Agent activity changes independently of filesystem and environment facts.
pub struct SubagentsState(String);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct SubagentsSnapshot {
    text: String,
}

impl SubagentsState {
    pub fn new(text: String) -> Self {
        let (open, close) = Self::type_markers();
        let framing_bytes = open.len() + HEADING.len() + CLOSING_NEWLINE.len() + close.len();
        // Keep room for the notice only if we need it. An input that wholly fits
        // should not lose a line merely because a notice would not fit after it.
        let mut remaining =
            codex_context_fragments::ModelContextBudget::new(1024).remaining_bytes() - framing_bytes;
        debug_assert!(remaining >= OMISSION_NOTICE.len());
        let mut retained = String::new();
        let mut has_line = false;
        let mut notice_checkpoint = None;
        for line in text.lines() {
            let separator = usize::from(has_line);
            let cost = line.len().saturating_add(separator);
            let accepted_escape_bytes = remaining.checked_sub(cost).and_then(|allowance| {
                line.bytes().try_fold(0_usize, |extra, byte| {
                    let extra = extra + match byte {
                        b'&' => 4,
                        b'<' | b'>' => 3,
                        _ => 0,
                    };
                    (extra <= allowance).then_some(extra)
                })
            });
            let Some(extra_escape_bytes) = accepted_escape_bytes else {
                if let Some(checkpoint) = notice_checkpoint {
                    retained.truncate(checkpoint);
                    retained.push('\n');
                } else {
                    retained.clear();
                }
                retained.push_str(OMISSION_NOTICE);
                break;
            };
            remaining -= cost + extra_escape_bytes;
            if has_line {
                retained.push('\n');
            }
            retained.push_str(line);
            has_line = true;
            if remaining > OMISSION_NOTICE.len() {
                notice_checkpoint = Some(retained.len());
            }
        }
        Self(retained)
    }
}

impl WorldStateSection for SubagentsState {
    const ID: &'static str = "subagents";
    type Snapshot = SubagentsSnapshot;

    fn snapshot(&self) -> SubagentsSnapshot {
        SubagentsSnapshot {
            text: self.0.clone(),
        }
    }

    fn records_delivery() -> bool {
        true
    }

    fn required() -> bool {
        // This already-bounded activity snapshot replaces prior execution facts,
        // including agents that stopped. It must not leave an old list current.
        true
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "user" && Self::matches_text(text)
    }

    fn needs_full_history_retraction(&self, items: &[codex_protocol::models::ResponseItem]) -> bool {
        self.0.is_empty()
            && super::retained_texts(items, "user")
                .rfind(|text| Self::matches_legacy_fragment("user", text))
                .is_some_and(|text| !text.contains(&self.render()))
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, SubagentsSnapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        match previous {
            PreviousSectionState::Known(previous) if previous.text == self.0 => None,
            PreviousSectionState::Absent if self.0.is_empty() => None,
            _ => Some(Box::new(Self(self.0.clone()))),
        }
    }
}

impl ContextualUserFragment for SubagentsState {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        codex_context_fragments::user_context::SUBAGENTS
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let text = if self.0.is_empty() { "none" } else { &self.0 };
        let mut rendered = HEADING.to_string();
        push_xml_escaped_text(&mut rendered, text);
        rendered.push_str(CLOSING_NEWLINE);
        std::borrow::Cow::Owned(rendered)
    }
}
