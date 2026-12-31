//! Persistent-mode guidance and per-turn deadline changes in retained developer context.

use super::PreviousSectionState;
use super::WorldStateSection;
use super::delivery_digest;
use super::retained_texts;
use crate::context::ContextualUserFragment;
use codex_context_fragments::RenderedContextFragment;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::PersistentTurnBudget;
use serde::Deserialize;
use serde::Serialize;

const MODE_OPEN: &str = "<persistent_mode>";
const MODE_CLOSE: &str = "</persistent_mode>";
const REPLACE_MODE: &str = "These persistent-mode instructions replace all previously provided persistent-mode instructions.";
const REMOVE_MODE: &str = "The previously provided persistent-mode instructions no longer apply.";
const BUDGET_OPEN: &str = "<developer_instructions>";
const BUDGET_CLOSE: &str = "</developer_instructions>";
const BUDGET_GUIDANCE: &str = r#"Use KD4's current time reminders and latest deadline to plan the remaining work.
This reasoning budget replaces any earlier one. It is not a target duration or permission to expand scope.
Respect the user's time limits. Do not rush verification or keep working just to fill the window."#;
const DEADLINE: &str = "Reasoning deadline:";
const RENEWABLE_DEADLINE: &str = "Current reasoning deadline (renewable):";
const REPLACE_DEADLINE: &str = "This replaces the previous task deadline.";
const REMOVE_BUDGET: &str = "The previous reasoning budget and deadline no longer apply.";

fn developer(text: String) -> Box<dyn ContextualUserFragment> {
    Box::new(RenderedContextFragment::new("developer", text))
}

pub struct PersistentModeState(pub String);

#[derive(Serialize, Deserialize, PartialEq)]
pub struct ModeSnapshot {
    instructions: Option<String>,
}

impl WorldStateSection for PersistentModeState {
    const ID: &'static str = "persistent_mode";
    type Snapshot = ModeSnapshot;

    fn required() -> bool { true }
    fn records_delivery() -> bool { true }

    fn matches_fragment(role: &str, text: &str) -> bool {
        role == "developer" && text.starts_with(MODE_OPEN) && text.ends_with(MODE_CLOSE)
    }

    fn needs_full_history_retraction(&self, items: &[ResponseItem]) -> bool {
        self.0.is_empty() && retained_texts(items, "developer")
            .rfind(|text| Self::matches_fragment("developer", text))
            .is_some_and(|text| text != format!("{MODE_OPEN}\n{REMOVE_MODE}\n{MODE_CLOSE}"))
    }

    fn snapshot(&self) -> ModeSnapshot {
        ModeSnapshot { instructions: (!self.0.is_empty()).then(|| delivery_digest(&self.0)) }
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, ModeSnapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        let replacing = match previous {
            PreviousSectionState::Known(old) if old == &self.snapshot() => return None,
            PreviousSectionState::Known(old) => old.instructions.is_some(),
            PreviousSectionState::Unknown => true,
            PreviousSectionState::Absent => false,
        };
        let body = match (self.0.as_str(), replacing) {
            ("", false) => return None,
            ("", true) => REMOVE_MODE.to_owned(),
            (text, true) => format!("{REPLACE_MODE}\n\n{text}"),
            (text, false) => text.to_owned(),
        };
        Some(developer(format!("{MODE_OPEN}\n{body}\n{MODE_CLOSE}")))
    }
}

#[derive(Default)]
pub struct PersistentTurnBudgetState {
    deadline: String,
    snapshot: BudgetSnapshot,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BudgetSnapshot {
    instructions: Option<String>,
    deadline: Option<String>,
}

impl PersistentTurnBudgetState {
    pub fn new(turn_id: &str, budget: &PersistentTurnBudget, deadline: &str) -> Self {
        let label = if budget.effective_refresh_interval_seconds().is_some() {
            RENEWABLE_DEADLINE
        } else {
            DEADLINE
        };
        let deadline = format!("{label} {deadline}");
        // Two turns can start in the same second; a new turn always receives the full budget.
        let snapshot = BudgetSnapshot {
            instructions: Some(delivery_digest(&format!("{turn_id}\0{BUDGET_GUIDANCE}"))),
            deadline: Some(delivery_digest(&deadline)),
        };
        Self { deadline, snapshot }
    }
}

impl WorldStateSection for PersistentTurnBudgetState {
    const ID: &'static str = "persistent_turn_budget";
    type Snapshot = BudgetSnapshot;

    fn required() -> bool { true }
    fn records_delivery() -> bool { true }

    fn matches_fragment(role: &str, text: &str) -> bool {
        role == "developer" && (text == REMOVE_BUDGET || (text.starts_with(BUDGET_OPEN)
            && (text.contains(&format!("{BUDGET_CLOSE}\n\n"))
                || text.ends_with(&format!("{REPLACE_DEADLINE}{BUDGET_CLOSE}")))))
    }

    fn needs_full_history_retraction(&self, items: &[ResponseItem]) -> bool {
        self.snapshot.instructions.is_none() && retained_texts(items, "developer")
            .rfind(|text| Self::matches_fragment("developer", text))
            .is_some_and(|text| text != REMOVE_BUDGET)
    }

    fn snapshot(&self) -> BudgetSnapshot {
        self.snapshot.clone()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, BudgetSnapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        let text = match previous {
            PreviousSectionState::Known(old) if old == &self.snapshot => return None,
            PreviousSectionState::Absent if self.snapshot.instructions.is_none() => return None,
            _ if self.snapshot.instructions.is_none() => REMOVE_BUDGET.to_owned(),
            PreviousSectionState::Known(old) if old.instructions == self.snapshot.instructions => {
                format!("{BUDGET_OPEN}{} {REPLACE_DEADLINE}{BUDGET_CLOSE}", self.deadline)
            }
            _ => format!("{BUDGET_OPEN}{BUDGET_GUIDANCE}{BUDGET_CLOSE}\n\n{}", self.deadline),
        };
        Some(developer(text))
    }
}
