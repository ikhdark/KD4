//! Owns the user messages that came in while a plan was open, until its last step is completed.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::strip_user_message_prefix;

use super::PlanLineage;
use super::PlanStore;
use super::scope::NativeInput;
use super::scope::native_input;

/// Enough to recognize a request; the message itself is in the history.
const MAX_MESSAGE_CHARS: usize = 200;
const MAX_MESSAGES: usize = 20;

/// In order of arrival. The live plan and the replay of its history collect them the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaterMessages {
    pub texts: Vec<String>,
    /// How many older ones are not among the texts.
    pub omitted: usize,
    /// A restored session may lack some that came before it.
    pub earlier_unknown: bool,
    /// One of them came into the turn that runs now. Never restored: that turn is over.
    steered: bool,
    /// Messages that are counted, so that a repeated append does not count twice.
    seen: Vec<String>,
}

/// Whether the plan has nothing left that a message could come in beside. A plan of inventory rows
/// alone has no step that could be the last one.
pub(super) fn is_closed(plan: &UpdatePlanArgs, lineage: Option<&PlanLineage>) -> bool {
    if plan.plan.is_empty() {
        lineage.is_none_or(|lineage| !lineage.has_open_work(plan))
    } else {
        plan.plan.iter().all(|step| step.status == StepStatus::Completed)
    }
}

impl LaterMessages {
    /// Counts an accepted user message. The caller knows that the plan is open.
    pub(super) fn observe(&mut self, item: &ResponseItem, steered: bool) {
        let Some((id, NativeInput::Message(content))) = native_input(item) else { return };
        // The message that starts a turn ends what was steered into the turn before it.
        self.steered = steered;
        if self.seen.iter().any(|seen| seen == id.as_str()) {
            return;
        }
        self.seen.push(id.to_string());
        for (index, part) in content.iter().enumerate() {
            if let ContentItem::InputText { text } = part
                && !crate::event_mapping::is_image_presentation_wrapper(content, index)
            {
                self.add(text);
            }
        }
    }

    fn add(&mut self, message: &str) {
        let request = strip_user_message_prefix(message);
        if request.trim().is_empty() {
            return;
        }
        if self.texts.len() == MAX_MESSAGES {
            self.texts.remove(0);
            self.omitted += 1;
        }
        self.texts.push(match request.char_indices().nth(MAX_MESSAGE_CHARS) {
            Some((end, _)) => format!("{}…", request[..end].trim_end()),
            None => request.to_owned(),
        });
    }

    /// Some that came before these may be missing.
    pub(super) fn incomplete(self) -> Self {
        Self { earlier_unknown: true, ..self }
    }

    pub(super) fn steered(&self) -> bool {
        self.steered
    }

    /// Hands them over once, so that no later update repeats them.
    pub(super) fn take(&mut self) -> Option<Self> {
        let taken = std::mem::take(self);
        (!taken.texts.is_empty() || taken.earlier_unknown).then_some(taken)
    }
}

impl PlanStore {
    /// Counts the user messages among items that were just recorded.
    pub async fn observe_inputs(&self, items: &[ResponseItem], steered: bool) {
        if !items.iter().any(|item| matches!(native_input(item), Some((_, NativeInput::Message(_))))) {
            return;
        }
        let mut current = self.current.lock().await;
        let Some(plan) = current.plan.as_ref() else { return };
        if is_closed(plan, Some(&current.lineage)) {
            return;
        }
        for item in items {
            current.later_messages.observe(item, steered);
        }
    }
}
