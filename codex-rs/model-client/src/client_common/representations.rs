//! The prepared sources are logical histories. Formatting and wire projection
//! happen after selection and must not change the source used for consumption.

use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use super::Prompt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SelectedInputRepresentation {
    Projected,
    StableContextFallback,
    ToolHistoryFallback,
    BothFallbacks,
}

impl SelectedInputRepresentation {
    // Match PreparedPromptInput::shared_prompt_projections. Slot zero is the
    // projected history; aliases retain their positions for tie breaking.
    const ALL: [Self; 4] = [
        Self::Projected,
        Self::StableContextFallback,
        Self::ToolHistoryFallback,
        Self::BothFallbacks,
    ];

    pub(crate) fn source_input(self, prompt: &Prompt) -> &Arc<[ResponseItem]> {
        match self {
            Self::Projected => &prompt.input,
            Self::StableContextFallback => &prompt.stable_context_fallback_input,
            Self::ToolHistoryFallback => &prompt.tool_history_fallback_input,
            Self::BothFallbacks => &prompt.stable_context_tool_history_fallback_input,
        }
    }

    fn source_input_mut(self, prompt: &mut Prompt) -> &mut Arc<[ResponseItem]> {
        match self {
            Self::Projected => &mut prompt.input,
            Self::StableContextFallback => &mut prompt.stable_context_fallback_input,
            Self::ToolHistoryFallback => &mut prompt.tool_history_fallback_input,
            Self::BothFallbacks => &mut prompt.stable_context_tool_history_fallback_input,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Projected => "projected",
            Self::StableContextFallback => "stable_context_fallback",
            Self::ToolHistoryFallback => "tool_history_fallback",
            Self::BothFallbacks => "stable_context_tool_history_fallback",
        }
    }

    pub(crate) fn uses_tool_history_fallback(self) -> bool {
        matches!(self, Self::ToolHistoryFallback | Self::BothFallbacks)
    }

    /// A fallback requires recomputing provenance even if its storage is shared.
    pub(crate) fn is_reprojected(self) -> bool {
        self != Self::Projected
    }
}

impl Prompt {
    /// Logical sources in prepared order, including aliases.
    pub fn input_sources(&self) -> [&Arc<[ResponseItem]>; 4] {
        SelectedInputRepresentation::ALL.map(|selection| selection.source_input(self))
    }

    fn grouped_input_sources(&self) -> [(usize, &Arc<[ResponseItem]>); 4] {
        let inputs = self.input_sources();
        std::array::from_fn(|i| {
            let first = inputs[..i]
                .iter()
                .position(|prior| Arc::ptr_eq(prior, inputs[i]))
                .unwrap_or(i);
            (first, inputs[i])
        })
    }

    pub(super) fn distinct_input_sources(&self) -> impl Iterator<Item = &Arc<[ResponseItem]>> {
        self.grouped_input_sources()
            .into_iter()
            .enumerate()
            .filter_map(|(i, (first, input))| (i == first).then_some(input))
    }

    /// Compute once per allocation and preserve all four slots in the result.
    pub fn map_input_sources<'a, T: Clone>(
        &'a self,
        mut map: impl FnMut(&'a Arc<[ResponseItem]>) -> T,
    ) -> [T; 4] {
        let mut mapped = [const { None }; 4];
        self.grouped_input_sources()
            .map(|(first, input)| mapped[first].get_or_insert_with(|| map(input)).clone())
    }

    /// Update each distinct source at its first slot, keeping aliases shared.
    pub fn update_input_sources(
        &mut self,
        mut update: impl FnMut(usize, &mut Arc<[ResponseItem]>),
    ) {
        let slots = SelectedInputRepresentation::ALL;
        let first = self.grouped_input_sources().map(|(first, _)| first);
        // Release aliases before Arc::make_mut so they don't force a history copy.
        for (i, slot) in slots.into_iter().enumerate() {
            if first[i] != i {
                *slot.source_input_mut(self) = Arc::default();
            }
        }
        for (i, slot) in slots.into_iter().enumerate() {
            if first[i] == i {
                update(i, slot.source_input_mut(self));
            } else {
                *slot.source_input_mut(self) = Arc::clone(slots[first[i]].source_input(self));
            }
        }
        self.digests.history = None;
    }
}
