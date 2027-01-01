//! Owns a shared value that readers take whole while a writer replaces it.

use std::sync::PoisonError;
use std::sync::RwLock;

/// Holds a cheap handle such as `Arc<T>` or `Option<Arc<T>>`. The lock covers only the
/// clone or the exchange of that handle, never work with the value, so it can be used
/// from async code.
#[derive(Debug, Default)]
pub struct CurrentValue<H>(RwLock<H>);

impl<H> CurrentValue<H> {
    pub const fn new(handle: H) -> Self {
        Self(RwLock::new(handle))
    }

    pub fn load(&self) -> H
    where
        H: Clone,
    {
        self.0.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn store(&self, handle: H) {
        let previous = std::mem::replace(&mut *self.0.write().unwrap_or_else(PoisonError::into_inner), handle);
        // The guard is gone here. The last handle to a value can run a long destructor.
        drop(previous);
    }
}
