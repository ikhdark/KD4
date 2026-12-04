use crate::StdError;
use core::ptr;

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
use alloc::vec::{self, Vec};
#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
use core::cell::{RefCell, RefMut};
#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
use core::ptr::NonNull;

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
pub(crate) use crate::Chain;

#[cfg(all(not(feature = "std"), anyhow_no_core_error))]
pub(crate) struct Chain<'a> {
    state: ChainState<'a>,
}

type Source<'a> = &'a (dyn StdError + 'static);

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
type Snapshot = vec::IntoIter<NonNull<dyn StdError + 'static>>;

// Brent-style detection checks only links already obtained from source(); a
// lookahead traversal could observe different links for stateful errors.
#[derive(Clone)]
struct Links<'a> {
    next: Option<Source<'a>>,
    checkpoint: Option<Source<'a>>,
    span: usize,
    offset: usize,
}

impl<'a> Links<'a> {
    fn new(next: Option<Source<'a>>) -> Self {
        Self { next, checkpoint: next, span: 1, offset: 0 }
    }

    fn follow(&mut self) -> Option<Source<'a>> {
        let error = self.next?;
        self.next = error.source();
        self.offset += 1;
        if let Some(next) = self.next {
            if self.checkpoint.map_or(false, |checkpoint| ptr::eq(checkpoint, next)) {
                self.next = None;
            } else if self.offset == self.span {
                self.checkpoint = Some(next);
                self.span = self.span.saturating_mul(2);
                self.offset = 0;
            }
        }
        Some(error)
    }
}

#[derive(Clone)]
pub(crate) struct ChainState<'a> {
    links: Links<'a>,
    // A first length query or reverse step resolves all remaining links.
    // The raw pointers avoid making Chain invariant in 'a through RefCell.
    // They are only ever populated from next and its sources, all of which
    // live for 'a. No method can insert a shorter-lived reference.
    #[cfg(any(feature = "std", not(anyhow_no_core_error)))]
    snapshot: RefCell<Option<Snapshot>>,
}

impl<'a> Chain<'a> {
    #[cold]
    pub fn new(head: Source<'a>) -> Self {
        Self::from_next(Some(head))
    }

    fn from_next(next: Option<Source<'a>>) -> Self {
        Chain {
            state: ChainState {
                links: Links::new(next),
                #[cfg(any(feature = "std", not(anyhow_no_core_error)))]
                snapshot: RefCell::new(None),
            },
        }
    }

    #[cfg(any(feature = "std", not(anyhow_no_core_error)))]
    fn snapshot(&self) -> RefMut<'_, Snapshot> {
        if self.state.snapshot.borrow().is_none() {
            let mut rest = Vec::new();
            let mut links = self.state.links.clone();
            while let Some(error) = links.follow() {
                rest.push(NonNull::from(error));
            }
            // Do not hold a borrow of the cache while invoking user source()
            // implementations. Keep any snapshot installed by a nested query.
            self.state
                .snapshot
                .borrow_mut()
                .get_or_insert(rest.into_iter());
        }
        RefMut::map(self.state.snapshot.borrow_mut(), |snapshot| {
            snapshot.as_mut().unwrap()
        })
    }
}

impl<'a> Iterator for Chain<'a> {
    type Item = Source<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        #[cfg(any(feature = "std", not(anyhow_no_core_error)))]
        if let Some(rest) = self.state.snapshot.get_mut() {
            // The snapshot holds pointers to sources borrowed for 'a.
            return rest.next().map(|error| unsafe { error.as_ref() });
        }

        self.state.links.follow()
    }

    #[cfg(any(feature = "std", not(anyhow_no_core_error)))]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.len();
        (len, Some(len))
    }
}

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
impl DoubleEndedIterator for Chain<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        // The snapshot holds pointers to sources borrowed for 'a.
        self.snapshot()
            .next_back()
            .map(|error| unsafe { error.as_ref() })
    }
}

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
impl ExactSizeIterator for Chain<'_> {
    fn len(&self) -> usize {
        self.snapshot().len()
    }
}

#[cfg(any(feature = "std", not(anyhow_no_core_error)))]
impl Default for Chain<'_> {
    fn default() -> Self {
        Self::from_next(None)
    }
}
