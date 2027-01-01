//! The accepted user inputs that a plan update may rely on.

use codex_protocol::ResponseItemId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

mod whole_sentences;

use crate::user_decision::AcceptedUserDecision;
use whole_sentences::as_spoken;
use whole_sentences::find_quote;

pub(super) enum NativeInput<'a> {
    Message(&'a [ContentItem]),
    Answer(AcceptedUserDecision),
}

/// Live staging and ordered replay must agree on which items can be cited.
pub(super) fn native_input(item: &ResponseItem) -> Option<(&ResponseItemId, NativeInput<'_>)> {
    let id = item.id()?;
    if let ResponseItem::Message { role, content, .. } = item
        && role == "user" && crate::event_mapping::is_user_input_item_id(id)
    {
        return Some((id, NativeInput::Message(content)));
    }
    AcceptedUserDecision::from_item(item).map(|decision| (id, NativeInput::Answer(decision)))
}

impl PlanScopeInputs {
    /// Read this turn's user texts, and find the accepted input that contains the quoted words.
    /// The identity of a native input says who wrote it: no wording can turn it into host
    /// context, and nothing else can pass for it.
    pub fn for_turn<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
        turn_id: &str,
        quote: Option<&str>,
    ) -> Self {
        let quote = quote.map(as_spoken).filter(|words| !words.is_empty());
        let mut inputs = Self::default();
        let mut previous = None;
        for item in items {
            let Some((id, input)) = native_input(item) else {
                if quote.is_some() && !matches!(item, ResponseItem::Message { role, .. }
                    if role == "developer" || role == "user")
                {
                    previous = Some(item);
                }
                continue;
            };
            let prior = previous.take();
            inputs.prior_answer = None;
            inputs.input_ids.push(id.to_string());
            let content = match input {
                NativeInput::Answer(decision) => {
                    if let Some(words) = &quote {
                        for answer in decision.answers.values().flatten() {
                            inputs.look_for(words, id, answer);
                        }
                    }
                    continue;
                }
                NativeInput::Message(content) => content,
            };
            let mut parts = Vec::new();
            let this_turn = item.turn_id() == Some(turn_id);
            for (index, part) in content.iter().enumerate() {
                let ContentItem::InputText { text } = part else { continue };
                if text.trim().is_empty() || crate::event_mapping::is_image_presentation_wrapper(content, index) {
                    continue;
                }
                if quote.is_some() {
                    parts.push(text.as_str());
                }
                if this_turn {
                    let source = PlanInputReference::to(id, text);
                    inputs.turn_inputs.push(AcceptedInput { text: text.clone(), source });
                }
            }
            // A part boundary, like a line break, cannot detach a negation.
            if let Some(words) = &quote {
                inputs.look_for(words, id, &parts.join("\n"));
                if this_turn && matches!(&inputs.quoted, Quoted::Whole(source) if source.input_id == id.as_str())
                    && let Some(answer) = prior
                    && let ResponseItem::Message {
                        role, content, phase: Some(MessagePhase::FinalAnswer), ..
                    } = answer
                    && role == "assistant"
                    && let Some(previous_turn) = answer.turn_id().filter(|turn| *turn != turn_id)
                    && let Some(answer_id) = answer.id()
                    && let [ContentItem::OutputText { text }] = content.as_slice()
                {
                    inputs.prior_answer = Some(PriorAnswer {
                        id: answer_id.to_string(), turn: previous_turn.to_owned(), text: text.clone(),
                    });
                }
            }
        }
        inputs
    }

    fn look_for(&mut self, words: &str, id: &ResponseItemId, text: &str) {
        // Do not fall back to an older complete quote when the user has
        // repeated it inside a later sentence that could reverse its meaning.
        let found = find_quote(text, words, id);
        if !matches!(found, Quoted::Missing) {
            self.quoted = found;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanInputReference {
    pub(super) input_id: String,
    pub(super) sha256: String,
}

impl PlanInputReference {
    fn to(input: &ResponseItemId, text: &str) -> Self {
        Self { input_id: input.to_string(), sha256: hex::encode(Sha256::digest(text.as_bytes())) }
    }
}

/// One accepted user text that the ledger keeps.
#[derive(Debug)]
pub(super) struct AcceptedInput {
    pub(super) text: String,
    pub(super) source: PlanInputReference,
}

/// Read from history only for a plan that starts new work, for steering and for a withdrawal.
/// Never populated from model arguments, rendered context, tool output or inter-agent messages.
#[derive(Debug, Default)]
pub struct PlanScopeInputs {
    pub(super) turn_inputs: Vec<AcceptedInput>,
    pub(super) input_ids: Vec<String>,
    pub(super) quoted: Quoted,
    pub(super) prior_answer: Option<PriorAnswer>,
}

/// Only the terminal answer immediately preceding the quoted current request.
/// Never interpret an answer, a quote or a source reference as a permission.
#[derive(Debug)]
pub(super) struct PriorAnswer {
    pub(super) id: String,
    pub(super) turn: String,
    pub(super) text: String,
}

#[derive(Debug, Default)]
pub(super) enum Quoted {
    #[default]
    Missing,
    Part,
    Whole(PlanInputReference),
}
