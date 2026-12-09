use std::fmt;
use std::sync::Arc;

use codex_protocol::capabilities::SelectedCapabilityRoot;

use crate::Environment;
use crate::EnvironmentManager;
use crate::ExecutorFileSystem;

/// A selected capability root paired with its exact process-local owner.
#[derive(Clone)]
pub struct ResolvedSelectedCapabilityRoot {
    selected_root: SelectedCapabilityRoot,
    environment: Arc<Environment>,
}

impl ResolvedSelectedCapabilityRoot {
    pub fn selected_root(&self) -> &SelectedCapabilityRoot {
        &self.selected_root
    }

    pub fn environment(&self) -> &Arc<Environment> {
        &self.environment
    }

    pub fn file_system(&self) -> Arc<dyn ExecutorFileSystem> {
        self.environment.get_filesystem()
    }
}

impl EnvironmentManager {
    /// Binds a local root to the same owner used for catalog lookup and reads.
    pub fn capture_selected_capability_root(
        &self,
        selected_root: &SelectedCapabilityRoot,
    ) -> ResolvedSelectedCapabilityRoot {
        ResolvedSelectedCapabilityRoot {
            selected_root: selected_root.clone(),
            environment: self.environment(),
        }
    }

    pub fn resolve_selected_capability_roots(
        &self,
        selected_roots: &[SelectedCapabilityRoot],
    ) -> Vec<ResolvedSelectedCapabilityRoot> {
        selected_roots
            .iter()
            .map(|root| self.capture_selected_capability_root(root))
            .collect()
    }
}

impl fmt::Debug for ResolvedSelectedCapabilityRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResolvedSelectedCapabilityRoot")
            .field("selected_root", &self.selected_root)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ResolvedSelectedCapabilityRoot {
    fn eq(&self, other: &Self) -> bool {
        self.selected_root == other.selected_root
            && Arc::ptr_eq(&self.environment, &other.environment)
    }
}

impl Eq for ResolvedSelectedCapabilityRoot {}

impl std::hash::Hash for ResolvedSelectedCapabilityRoot {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.selected_root.id, state);
        std::hash::Hash::hash(&(Arc::as_ptr(&self.environment) as usize), state);
    }
}
