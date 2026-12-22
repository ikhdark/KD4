use alloc::{boxed::Box, vec::Vec};
use std::collections::HashSet;

const INDEX_AT: usize = 32;
pub(crate) use tracing_core::span::Id;

#[derive(Debug)]
struct ContextId {
    id: Id,
    duplicate: bool,
}

/// `SpanStack` tracks what spans are currently executing on a thread-local basis.
///
/// A "separate current span" for each thread is a semantic choice, as each span
/// can be executing in a different thread.
#[derive(Debug, Default)]
pub(crate) struct SpanStack {
    stack: Vec<ContextId>,
    #[expect(clippy::box_collection, reason = "Keep the rarely needed deep-stack index out of the per-thread hot state")]
    entered: Option<Box<HashSet<u64>>>,
}

impl SpanStack {
    #[inline]
    pub(super) fn push(&mut self, id: Id) {
        let duplicate = if self.stack.len() < INDEX_AT {
            self.stack.iter().any(|i| i.id == id)
        } else {
            self.indexed_push(&id)
        };
        self.stack.push(ContextId { id, duplicate });
    }

    #[cold]
    #[inline(never)]
    fn indexed_push(&mut self, id: &Id) -> bool {
        let stack = &self.stack;
        let entered = self.entered.get_or_insert_with(|| {
            Box::new(stack.iter().map(|e| e.id.into_u64()).collect())
        });
        !entered.insert(id.into_u64())
    }

    #[cold]
    #[inline(never)]
    fn indexed_pop(&mut self, id: Id, duplicate: bool) {
        if self.stack.len() == INDEX_AT {
            self.entered = None;
        } else if !duplicate {
            if let Some(entered) = &mut self.entered {
                entered.remove(&id.into_u64());
            }
        }
    }

    #[inline]
    pub(super) fn pop(&mut self, expected_id: &Id) -> bool {
        let ContextId { id, duplicate } = if matches!(self.stack.last(), Some(e) if &e.id == expected_id) {
            self.stack.pop().expect("the final entry was checked")
        } else if let Some(index) = self.stack.iter().rposition(|e| &e.id == expected_id) {
            self.stack.remove(index)
        } else {
            return false;
        };
        if self.stack.len() >= INDEX_AT {
            self.indexed_pop(id, duplicate);
        }
        !duplicate
    }

    #[inline]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Id> {
        self.stack
            .iter()
            .rev()
            .filter_map(|ContextId { id, duplicate }| if !*duplicate { Some(id) } else { None })
    }

    #[inline]
    pub(crate) fn current(&self) -> Option<&Id> {
        self.iter().next()
    }
}
