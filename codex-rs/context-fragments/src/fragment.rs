use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;

/// Type-erased registration for a contextual user fragment.
///
/// Implementations are used by context filtering code to recognize injected
/// fragments without constructing the concrete context payload.
pub trait FragmentRegistration: Sync {
    fn matches_text(&self, text: &str) -> bool;
}

pub struct FragmentRegistrationProxy<T> {
    _marker: std::marker::PhantomData<fn() -> T>,
}

impl<T> FragmentRegistrationProxy<T> {
    pub const fn new() -> Self {
        Self {
            _marker: std::marker::PhantomData,
        }
    }
}

impl<T> Default for FragmentRegistrationProxy<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: ContextualUserFragment> FragmentRegistration for FragmentRegistrationProxy<T> {
    fn matches_text(&self, text: &str) -> bool {
        T::matches_text(text)
    }
}

/// Context payload that is injected as a message fragment.
///
/// Implementations own the response role and provide the exact fragment body.
/// Marked fragments also provide start/end markers used to recognize injected
/// context later. `render()` concatenates markers and body without adding
/// separators, so implementations should include any whitespace they need
/// between tags in `body()`. Unmarked fragments should leave both markers empty,
/// in which case the default helpers render only the body and never match
/// arbitrary text.
pub trait ContextualUserFragment {
    fn role(&self) -> &'static str;

    fn markers(&self) -> (&'static str, &'static str);

    fn body(&self) -> std::borrow::Cow<'_, str>;

    /// Render a whole body only if it fits the remaining body allowance.
    /// Expensive renderers may override this to reject a body before allocating it.
    fn body_if_fits(&self, max_bytes: usize) -> Option<std::borrow::Cow<'_, str>> {
        let body = self.body();
        (body.len() <= max_bytes).then_some(body)
    }

    /// Whether aggregate budgeting may truncate the rendered body as plain text.
    /// Structured bodies and escaped payloads must opt out to remain intact.
    fn can_truncate_body(&self) -> bool {
        true
    }

    fn type_markers() -> (&'static str, &'static str)
    where
        Self: Sized;

    fn matches_text(text: &str) -> bool
    where
        Self: Sized,
    {
        let (start_marker, end_marker) = Self::type_markers();
        matches_marked_text(start_marker, end_marker, text)
    }

    fn render(&self) -> String {
        let (start_marker, end_marker) = self.markers();
        let body = self.body();
        if start_marker.is_empty() && end_marker.is_empty() {
            return body.into_owned();
        }

        format!("{start_marker}{body}{end_marker}")
    }

    fn into(self) -> ResponseItem
    where
        Self: Sized,
    {
        ResponseItem::Message {
            id: None,
            role: self.role().to_string(),
            content: vec![ContentItem::InputText {
                text: self.render(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn into_boxed_response_item(self: Box<Self>) -> ResponseItem {
        ResponseItem::Message {
            id: None,
            role: self.role().to_string(),
            content: vec![ContentItem::InputText {
                text: self.render(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    }

    fn into_response_input_item(self) -> ResponseInputItem
    where
        Self: Sized,
    {
        ResponseInputItem::Message {
            role: self.role().to_string(),
            content: vec![ContentItem::InputText {
                text: self.render(),
            }],
            phase: None,
        }
    }
}

pub(crate) fn matches_marked_text(start_marker: &str, end_marker: &str, text: &str) -> bool {
    if start_marker.is_empty() || end_marker.is_empty() {
        return false;
    }

    let trimmed = text.trim_start();
    if !trimmed
        .get(..start_marker.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(start_marker))
    {
        return false;
    }
    let trimmed = trimmed.trim_end();
    if trimmed.len() < start_marker.len().saturating_add(end_marker.len()) {
        return false;
    }
    let end = trimmed.len() - end_marker.len();
    if !trimmed
        .get(end..)
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(end_marker))
    {
        return false;
    }

    // Only a single complete wrapper is a legacy context fragment; a closing
    // marker before the final one may be followed by actual user instructions.
    let body = &trimmed[start_marker.len()..end];
    let end_marker = end_marker.as_bytes();
    if matches!(
        start_marker,
        "<task_capsule_v1>" | "<subagent_notification>" | "<codex_task_state>"
    ) && body.trim_start().starts_with('{')
    {
        return !contains_marker_outside_json_string(body.as_bytes(), end_marker);
    }
    !body
        .as_bytes()
        .windows(end_marker.len())
        .any(|candidate| candidate.eq_ignore_ascii_case(end_marker))
}

fn contains_marker_outside_json_string(body: &[u8], marker: &[u8]) -> bool {
    // These wrappers contain raw JSON, so a marker inside a quoted value
    // (such as an agent's error or task objective) is not a closing delimiter.
    let mut in_string = false;
    let mut escaped = false;
    for (index, &byte) in body.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if byte == b'\\' && in_string {
            escaped = true;
        } else if byte == b'"' {
            in_string = !in_string;
        } else if !in_string
            && byte.eq_ignore_ascii_case(&marker[0])
            && body[index..]
                .get(..marker.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(marker))
        {
            return true;
        }
    }
    false
}
