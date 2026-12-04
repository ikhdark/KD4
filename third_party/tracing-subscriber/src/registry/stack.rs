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
        let ContextId { id, duplicate } = if self.stack.last().is_some_and(|e| &e.id == expected_id) {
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

#[cfg(test)]
mod tests {
    use super::{Id, SpanStack};

    #[test]
    fn indexed_reentry_and_out_of_order_exits_keep_the_original_entry() {
        let mut stack = SpanStack::default();
        for raw in 1..=64 {
            stack.push(Id::from_u64(raw));
        }
        let first = Id::from_u64(1);
        let interior = Id::from_u64(40);
        stack.push(first.clone());
        assert!(stack.entered.is_some());
        assert_eq!(stack.current(), Some(&Id::from_u64(64)));
        assert!(stack.pop(&interior));
        stack.push(interior.clone());
        assert_eq!(stack.current(), Some(&interior));
        assert!(!stack.pop(&first));
        assert!(stack.pop(&first));

        while let Some(current) = stack.current().cloned() {
            assert!(stack.pop(&current));
        }
        assert!(stack.entered.is_none());
        stack.push(first.clone());
        assert_eq!(stack.current(), Some(&first));
        assert!(stack.pop(&first));
    }

    #[test]
    fn pop_last_span() {
        let mut stack = SpanStack::default();
        let id = Id::from_u64(1);
        stack.push(id.clone());

        assert!(stack.pop(&id));
    }

    #[test]
    fn pop_first_span() {
        let mut stack = SpanStack::default();
        stack.push(Id::from_u64(1));
        stack.push(Id::from_u64(2));

        let id = Id::from_u64(1);
        assert!(stack.pop(&id));
    }
}
