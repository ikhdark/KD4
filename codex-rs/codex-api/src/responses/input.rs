use codex_protocol::models::ResponseItem;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Request input can prepend the Responses Lite envelope without copying its
/// shared history. Contiguous access remains available for legacy consumers,
/// but serialization and ordinary iteration never materialize that copy.
///
/// Iteration, indexing, serialization and contiguous access use the sent
/// order. A builder can send selected history items inside the envelope
/// (`with_hoisted_history`); `history()` and its indices are unchanged.
#[derive(Debug, Clone, Default)]
pub struct ResponsesInput {
    prefix: Arc<[ResponseItem]>,
    shared: Arc<[ResponseItem]>,
    history_overrides: Arc<BTreeMap<usize, Arc<ResponseItem>>>,
    materialized_history: Arc<std::sync::OnceLock<Arc<[ResponseItem]>>>,
    /// Ascending history indices sent at `hoist_at` within the envelope.
    hoisted: Arc<[usize]>,
    hoist_at: usize,
    contiguous: Arc<std::sync::OnceLock<Arc<[ResponseItem]>>>,
}

impl ResponsesInput {
    pub fn with_prefix(prefix: Vec<ResponseItem>, shared: Arc<[ResponseItem]>) -> Self {
        Self::with_shared_prefix(prefix.into(), shared)
    }

    /// Bind an immutable request envelope to the history for this dispatch.
    pub fn with_shared_prefix(prefix: Arc<[ResponseItem]>, shared: Arc<[ResponseItem]>) -> Self {
        Self {
            prefix,
            shared,
            history_overrides: Arc::default(),
            materialized_history: Arc::default(),
            hoisted: Arc::from([]),
            hoist_at: 0,
            contiguous: Arc::default(),
        }
    }

    /// Attach sparse wire-only history replacements without copying the history.
    /// They retain source indices and cannot add or remove items.
    pub fn with_history_overrides(
        mut self,
        overrides: Arc<BTreeMap<usize, Arc<ResponseItem>>>,
    ) -> Self {
        self.history_overrides = overrides;
        self.materialized_history = Arc::default();
        self.contiguous = Arc::default();
        self
    }

    /// Replace the envelope while retaining the selected history and its overrides.
    pub fn with_shared_envelope(mut self, prefix: Arc<[ResponseItem]>) -> Self {
        self.prefix = prefix;
        self.clear_hoist();
        self.contiguous = Arc::default();
        self
    }

    fn history_item(&self, index: usize) -> &ResponseItem {
        self.history_overrides.get(&index).map_or_else(
            || &self.shared[index],
            Arc::as_ref,
        )
    }

    /// Filter before attaching the request envelope. Keep the source of each
    /// retained override at its new position instead of baking it into history.
    pub fn without_configuration_updates(&self) -> Self {
        let mut history = Vec::with_capacity(self.shared.len());
        let mut overrides = BTreeMap::new();
        for (index, source) in self.shared.iter().enumerate() {
            if matches!(self.history_item(index), ResponseItem::ConfigurationUpdate { .. }) {
                continue;
            }
            if let Some(projected) = self.history_overrides.get(&index) {
                overrides.insert(history.len(), Arc::clone(projected));
            }
            history.push(source.clone());
        }
        Self::from(history).with_history_overrides(Arc::new(overrides))
    }

    /// Bind each projected history occurrence to its input before model-specific
    /// rewrites. Excludes the request-builder envelope, including when hoisted.
    pub fn history_sources(&self) -> impl Iterator<Item = &ResponseItem> {
        self.shared.iter()
    }

    pub fn history_iter(&self) -> impl DoubleEndedIterator<Item = &ResponseItem> {
        self.shared.iter().enumerate().map(|(index, item)| {
            self.history_overrides.get(&index).map_or(item, Arc::as_ref)
        })
    }

    /// Send the history items at `indices` (strictly ascending) before the
    /// envelope item at `at`, keeping their relative order. Invalid positions
    /// leave the input unchanged.
    pub fn with_hoisted_history(mut self, at: usize, indices: Vec<usize>) -> Self {
        let valid = at <= self.prefix.len()
            && indices.windows(2).all(|pair| pair[0] < pair[1])
            && indices.last().is_some_and(|&last| last < self.shared.len());
        if valid {
            self.hoisted = indices.into();
            self.hoist_at = at;
            self.contiguous = Arc::default();
        }
        self
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &ResponseItem> {
        let (envelope_head, envelope_tail) = self.prefix.split_at(self.hoist_at);
        // Hoisted indices are few and ascending; history after the last one
        // is sent unchanged.
        let tail_start = self.hoisted.last().map_or(0, |&last| last + 1);
        envelope_head
            .iter()
            .chain(self.hoisted.iter().map(move |&index| self.history_item(index)))
            .chain(envelope_tail.iter())
            .chain(
                (0..tail_start)
                    .filter(move |index| self.hoisted.binary_search(index).is_err())
                    .map(|index| self.history_item(index)),
            )
            .chain((tail_start..self.shared.len()).map(|index| self.history_item(index)))
    }

    /// Sent position of history item `index`.
    pub fn history_wire_index(&self, index: usize) -> usize {
        match self.hoisted.binary_search(&index) {
            Ok(rank) => self.hoist_at + rank,
            Err(before) => self.prefix.len() + self.hoisted.len() + index - before,
        }
    }

    /// Sent position of envelope item `index`.
    pub fn prepended_wire_index(&self, index: usize) -> usize {
        if index < self.hoist_at {
            index
        } else {
            index + self.hoisted.len()
        }
    }

    /// For a reordered dispatch, each sent item's position in the logical
    /// `prepended_items()` then `history()` sequence. `None` when the sent
    /// order is that sequence.
    pub fn logical_positions(&self) -> Option<Vec<usize>> {
        if self.hoisted.is_empty() {
            return None;
        }
        let envelope = self.prefix.len();
        let mut positions = Vec::with_capacity(self.len());
        positions.extend(0..self.hoist_at);
        positions.extend(self.hoisted.iter().map(|&index| envelope + index));
        positions.extend(self.hoist_at..envelope);
        positions.extend(
            (0..self.shared.len())
                .filter(|index| self.hoisted.binary_search(index).is_err())
                .map(|index| envelope + index),
        );
        Some(positions)
    }

    pub fn len(&self) -> usize {
        self.prefix.len() + self.shared.len()
    }
    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.shared.is_empty()
    }
    pub fn first(&self) -> Option<&ResponseItem> {
        self.iter().next()
    }

    /// Only the request-builder envelope; never includes conversation history.
    pub fn prepended_items(&self) -> &[ResponseItem] {
        &self.prefix
    }

    /// The selected provider history, excluding request-builder prefix items.
    pub fn history(&self) -> &Arc<[ResponseItem]> {
        if self.history_overrides.is_empty() {
            return &self.shared;
        }
        self.materialized_history
            .get_or_init(|| self.history_iter().cloned().collect::<Vec<_>>().into())
    }

    /// Apply a one-to-one wire normalization without materializing history.
    pub fn rewrite_items(&mut self, mut rewrite: impl FnMut(&ResponseItem) -> Option<ResponseItem>) {
        let mut changed = false;
        for index in 0..self.prefix.len() {
            if let Some(replacement) = rewrite(&self.prefix[index]) {
                Arc::make_mut(&mut self.prefix)[index] = replacement;
                changed = true;
            }
        }
        let mut history_changed = false;
        for index in 0..self.shared.len() {
            if let Some(replacement) = rewrite(self.history_item(index)) {
                Arc::make_mut(&mut self.history_overrides).insert(index, Arc::new(replacement));
                history_changed = true;
            }
        }
        if history_changed {
            self.materialized_history = Arc::default();
        }
        if changed || history_changed {
            self.contiguous = Arc::default();
        }
    }

    /// Indexed inspection (sent order) must not materialize the contiguous
    /// compatibility copy.
    pub fn get_item(&self, index: usize) -> Option<&ResponseItem> {
        let hoisted = self.hoisted.len();
        if index < self.hoist_at {
            self.prefix.get(index)
        } else if index < self.hoist_at + hoisted {
            Some(self.history_item(self.hoisted[index - self.hoist_at]))
        } else if index < self.prefix.len() + hoisted {
            self.prefix.get(index - hoisted)
        } else {
            // The rank-th history item that was not hoisted.
            let mut history_index = index - self.prefix.len() - hoisted;
            for &hoisted_index in self.hoisted.iter() {
                if hoisted_index > history_index {
                    break;
                }
                history_index += 1;
            }
            (history_index < self.shared.len()).then(|| self.history_item(history_index))
        }
    }

    pub fn update_segments(&mut self, mut update: impl FnMut(&mut Arc<[ResponseItem]>)) {
        if !self.history_overrides.is_empty() {
            self.shared = Arc::clone(self.history());
            self.history_overrides = Arc::default();
            self.materialized_history = Arc::default();
        }
        let lengths = (self.prefix.len(), self.shared.len());
        update(&mut self.prefix);
        update(&mut self.shared);
        if (self.prefix.len(), self.shared.len()) != lengths {
            self.clear_hoist();
        }
        // Other immutable request clones can retain their shared materialization.
        self.contiguous = Arc::default();
    }

    fn clear_hoist(&mut self) {
        self.hoisted = Arc::from([]);
        self.hoist_at = 0;
    }
}

impl From<Arc<[ResponseItem]>> for ResponsesInput {
    fn from(shared: Arc<[ResponseItem]>) -> Self {
        Self::with_prefix(Vec::new(), shared)
    }
}

impl From<Vec<ResponseItem>> for ResponsesInput {
    fn from(items: Vec<ResponseItem>) -> Self {
        Self::from(Arc::<[ResponseItem]>::from(items))
    }
}

impl std::ops::Deref for ResponsesInput {
    type Target = Arc<[ResponseItem]>;
    fn deref(&self) -> &Self::Target {
        if self.prefix.is_empty() && self.hoisted.is_empty() {
            return self.history();
        }
        self.contiguous
            .get_or_init(|| self.iter().cloned().collect::<Vec<_>>().into())
    }
}

impl std::ops::DerefMut for ResponsesInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        if !self.prefix.is_empty() || !self.hoisted.is_empty() {
            self.shared = Arc::clone(std::ops::Deref::deref(self));
            self.prefix = Arc::from([]);
            self.clear_hoist();
        } else if !self.history_overrides.is_empty() {
            self.shared = Arc::clone(self.history());
        }
        self.history_overrides = Arc::default();
        self.materialized_history = Arc::default();
        self.contiguous = Arc::default();
        &mut self.shared
    }
}

impl PartialEq for ResponsesInput {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Serialize for ResponsesInput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for item in self.iter() {
            sequence.serialize_element(&codex_protocol::models::ProviderItem(item))?;
        }
        sequence.end()
    }
}
