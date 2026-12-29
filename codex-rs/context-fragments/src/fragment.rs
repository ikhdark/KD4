use codex_protocol::models::ResponseItem;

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
        render_body(self.markers(), self.body())
    }

    fn into(self) -> ResponseItem
    where
        Self: Sized,
    {
        ContextualUserFragment::into(crate::RenderedContextFragment::new(self.role(), self.render()))
    }

    fn into_boxed_response_item(self: Box<Self>) -> ResponseItem {
        ContextualUserFragment::into(crate::RenderedContextFragment::new(self.role(), self.render()))
    }
}

pub(crate) fn render_body(
    (start_marker, end_marker): (&str, &str),
    body: std::borrow::Cow<'_, str>,
) -> String {
    if start_marker.is_empty() && end_marker.is_empty() {
        return body.into_owned();
    }
    format!("{start_marker}{body}{end_marker}")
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

    // Only a single complete wrapper is a context fragment; a closing
    // marker before the final one may be followed by actual user instructions.
    let body = &trimmed[start_marker.len()..end];
    let end_marker = end_marker.as_bytes();
    if start_marker == crate::user_context::TASK_CAPSULE.0 && body.trim_start().starts_with('{') {
        // Only valid JSON can make an internal marker part of a string.
        return serde_json::from_str::<serde::de::IgnoredAny>(body.trim()).is_ok();
    }
    !body
        .as_bytes()
        .windows(end_marker.len())
        .any(|candidate| candidate.eq_ignore_ascii_case(end_marker))
}

