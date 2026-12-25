//! Owns what a launch requester learns when the child process is created.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub(crate) trait SpawnLifecycle: std::fmt::Debug + Send + Sync {
    /// Returns file descriptors that must stay open across the child `exec()`.
    ///
    /// The returned descriptors must already be valid in the parent process and
    /// stay valid until `after_spawn()` runs, which is the first point where
    /// the parent may release its copies.
    fn inherited_fds(&self) -> Vec<i32> {
        Vec::new()
    }

    fn after_spawn(&mut self) {}

    fn owns_execution_resources(&self) -> bool {
        false
    }
}

pub(crate) type SpawnLifecycleHandle = Box<dyn SpawnLifecycle>;

/// Records process creation, so an owner can tell a definite pre-creation
/// failure from a possible start.
#[derive(Debug)]
pub(crate) struct ObservedSpawnLifecycle {
    spawned: Arc<AtomicBool>,
    _validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
}

impl ObservedSpawnLifecycle {
    pub(crate) fn new(
        spawned: Arc<AtomicBool>,
        validation_resource: Option<crate::validation_resources::ValidationResourceLease>,
    ) -> Self {
        Self { spawned, _validation_resource: validation_resource }
    }
}

impl SpawnLifecycle for ObservedSpawnLifecycle {
    fn after_spawn(&mut self) {
        self.spawned.store(true, Ordering::Release);
    }

    fn owns_execution_resources(&self) -> bool {
        self._validation_resource.is_some()
    }
}
