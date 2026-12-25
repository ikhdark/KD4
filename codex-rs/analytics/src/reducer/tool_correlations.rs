//! Keeps pending tool facts bounded with per-turn removal.

use std::collections::HashMap;

use super::MAX_PENDING_ANALYTICS_ITEMS;

// A global capacity limit with per-turn lookup/drop work.
pub(super) struct ToolCorrelations<V> {
    by_turn: HashMap<String, HashMap<ToolItemKey, V>>,
    len: usize,
}

impl<V> Default for ToolCorrelations<V> {
    fn default() -> Self {
        Self { by_turn: HashMap::new(), len: 0 }
    }
}

impl<V> ToolCorrelations<V> {
    pub(super) fn get_mut(&mut self, key: &ToolItemKey) -> Option<&mut V> {
        self.by_turn.get_mut(&key.turn_id)?.get_mut(key)
    }

    pub(super) fn try_insert(&mut self, key: ToolItemKey, value: V) -> bool {
        if self.len >= MAX_PENDING_ANALYTICS_ITEMS
            && !self.by_turn.get(&key.turn_id).is_some_and(|items| items.contains_key(&key))
        {
            tracing::warn!(target: super::REDUCER_TARGET, "dropping analytics tool correlation at capacity");
            return false;
        }
        let replaces = self.by_turn.entry(key.turn_id.clone()).or_default()
            .insert(key, value).is_some();
        if !replaces {
            self.len += 1;
        }
        true
    }

    pub(super) fn remove(&mut self, key: &ToolItemKey) -> Option<V> {
        let items = self.by_turn.get_mut(&key.turn_id)?;
        let value = items.remove(key)?;
        self.len -= 1;
        if items.is_empty() {
            self.by_turn.remove(&key.turn_id);
        }
        Some(value)
    }

    pub(super) fn take_turn(&mut self, turn_id: &str) -> HashMap<ToolItemKey, V> {
        let items = self.by_turn.remove(turn_id).unwrap_or_default();
        self.len -= items.len();
        items
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &ToolItemKey> {
        self.by_turn.values().flat_map(HashMap::keys)
    }
}

#[derive(Clone, Hash, Eq, PartialEq)]
pub(super) struct ToolItemKey {
    pub(super) thread_id: String,
    pub(super) turn_id: String,
    pub(super) item_id: String,
}
