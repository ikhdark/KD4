use crate::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;

/// An already-rendered fragment used after aggregate budget enforcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedContextFragment {
    role: &'static str,
    text: String,
}

impl RenderedContextFragment {
    pub fn new(role: &'static str, text: String) -> Self {
        Self { role, text }
    }
}

impl ContextualUserFragment for RenderedContextFragment {
    fn role(&self) -> &'static str {
        self.role
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.text)
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("", "")
    }

    fn can_truncate_body(&self) -> bool {
        false
    }

    fn into(self) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: self.role.to_string(),
            content: vec![ContentItem::InputText { text: self.text }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn into_boxed_response_item(self: Box<Self>) -> ResponseItem {
        ContextualUserFragment::into(*self)
    }

    fn into_response_input_item(self) -> ResponseInputItem {
        ResponseInputItem::Message {
            role: self.role.to_string(),
            content: vec![ContentItem::InputText { text: self.text }],
            phase: None,
        }
    }
}
