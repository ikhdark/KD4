use crate::ContextualUserFragment;
use codex_utils_string::approx_bytes_for_tokens;

/// Maximum approximate token budget for one aggregate model-context contribution.
pub const MAX_MODEL_CONTEXT_TOKENS: usize = 10_000;

const TRUNCATION_MARKER: &str = "\n[... context truncated ...]\n";

/// A shared hard budget for a collection of model-visible context fragments.
#[derive(Debug, Clone)]
pub struct ModelContextBudget {
    remaining_bytes: usize,
}

impl Default for ModelContextBudget {
    fn default() -> Self {
        Self::new(MAX_MODEL_CONTEXT_TOKENS)
    }
}

impl ModelContextBudget {
    pub fn new(max_tokens: usize) -> Self {
        Self {
            remaining_bytes: approx_bytes_for_tokens(max_tokens),
        }
    }

    pub fn remaining_bytes(&self) -> usize {
        self.remaining_bytes
    }

    /// Admit a whole item. Use this for structured fragments that must not be split.
    pub fn try_take(&mut self, text: &str) -> bool {
        self.try_take_bytes(text.len())
    }

    /// Charge an already-measured model-visible cost, including message envelopes.
    pub fn try_take_bytes(&mut self, bytes: usize) -> bool {
        if bytes > self.remaining_bytes {
            return false;
        }
        self.remaining_bytes -= bytes;
        true
    }

    /// Admit text, truncating the final admitted item within the remaining budget.
    pub fn take<'a>(&mut self, text: &'a str) -> Option<std::borrow::Cow<'a, str>> {
        self.take_up_to(text, self.remaining_bytes)
    }

    /// Admit text up to an item-specific byte cap while preserving the unused
    /// aggregate budget for later fragments.
    pub fn take_up_to<'a>(
        &mut self,
        text: &'a str,
        max_bytes: usize,
    ) -> Option<std::borrow::Cow<'a, str>> {
        let budget = self.remaining_bytes.min(max_bytes);
        if budget == 0 {
            return None;
        }
        if text.len() <= budget {
            self.remaining_bytes -= text.len();
            return Some(std::borrow::Cow::Borrowed(text));
        }

        let admitted = if budget < TRUNCATION_MARKER.len() {
            // An unmarked prefix can reverse a qualified instruction. Leave
            // the budget available for a later whole fragment instead.
            return None;
        } else {
            let text_budget = budget - TRUNCATION_MARKER.len();
            let prefix = &text[..text.floor_char_boundary(text_budget.div_ceil(2))];
            let suffix_start = text.ceil_char_boundary(text.len().saturating_sub(text_budget / 2));
            let suffix = &text[suffix_start..];
            format!("{prefix}{TRUNCATION_MARKER}{suffix}")
        };
        if admitted.is_empty() {
            return None;
        }
        self.remaining_bytes = self.remaining_bytes.saturating_sub(admitted.len());
        Some(std::borrow::Cow::Owned(admitted))
    }

    /// Admit a rendered fragment, truncating only its body so its start and end
    /// markers survive.
    ///
    /// Truncating rendered text can cut a marker, and a fragment missing either
    /// marker no longer matches its registration, so a user-role fragment would
    /// be treated as user input. When the markers leave no room for body text,
    /// the fragment is omitted without charging the budget. Fragments whose
    /// bodies cannot be truncated safely are admitted whole or omitted.
    pub fn take_fragment<F>(&mut self, fragment: &F) -> Option<String>
    where
        F: ContextualUserFragment + ?Sized,
    {
        let (start_marker, end_marker) = fragment.markers();
        let markers_len = start_marker.len().saturating_add(end_marker.len());
        let body_allowance = self.remaining_bytes.checked_sub(markers_len)?;
        let body = if fragment.can_truncate_body() {
            let body = fragment.body();
            if body.len() <= body_allowance {
                body
            } else {
                let mut body_budget = Self {
                    remaining_bytes: body_allowance,
                };
                std::borrow::Cow::Owned(body_budget.take(&body)?.into_owned())
            }
        } else {
            fragment.body_if_fits(body_allowance)?
        };
        let rendered = if markers_len == 0 {
            body.into_owned()
        } else {
            format!("{start_marker}{body}{end_marker}")
        };
        self.try_take_bytes(rendered.len()).then_some(rendered)
    }
}
