use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use codex_tools::ToolCall;
use codex_tools::ToolExecutor;

use crate::ExtensionData;

mod thread_lifecycle;

pub use thread_lifecycle::ThreadStartInput;

/// Boxed, sendable future returned by asynchronous extension contributors.
pub type ExtensionFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Extension contribution that adds developer capability texts during prompt assembly.
///
/// The texts may depend on session and thread state, not on turn-local state.
pub trait ContextContributor: Send + Sync {
    fn contribute_thread_context<'a>(
        &'a self,
        session_store: &'a ExtensionData,
        thread_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<String>>;
}

/// Contributor for host-owned thread lifecycle gates.
///
/// Implementations should use this callback to seed extension-private thread state. Heavy dependencies belong on the extension
/// value created by the host, not in these inputs.
pub trait ThreadLifecycleContributor<C: Sync>: Send + Sync {
    /// Called after host startup has initialized the thread-scoped store.
    ///
    /// Startup callbacks share a 30-second host phase budget. They must yield
    /// cooperatively and be cancellation safe: timeout or panic fails thread
    /// initialization. Keep external cleanup owned when this future is dropped.
    fn on_thread_start<'a>(&'a self, input: ThreadStartInput<'a, C>) -> ExtensionFuture<'a, ()>;
}

/// Contributor for host-owned configuration changes.
///
/// Implementations should treat the supplied values as immutable before/after
/// snapshots of the effective thread configuration.
pub trait ConfigContributor<C>: Send + Sync {
    /// Called after the host commits a changed thread configuration.
    fn on_config_changed(
        &self,
        thread_store: &ExtensionData,
        previous_config: &C,
        new_config: &C,
    );
}

/// One coherent executor catalog and the identity describing that catalog.
pub struct ToolSurfaceSnapshot {
    pub revision: u64,
    pub tools: Vec<Arc<dyn ToolExecutor<ToolCall>>>,
}

/// Extension contribution that exposes native tools owned by a feature.
pub trait ToolContributor: Send + Sync {
    /// Cheap identity for state that invalidates the contributor's cached tool surface.
    ///
    /// Change this value whenever rebuilding would change any host-cached tool specification
    /// (including schemas and descriptions), exposure, or routing/executor binding. Keep it stable
    /// for state changes that do not invalidate those cached results. Hosts use it to avoid
    /// constructing executor vectors merely to decide whether an already-built router remains valid.
    /// The revision stored with a router must describe the state used to construct that router.
    fn surface_revision(
        &self,
        _session_store: &ExtensionData,
        _thread_store: &ExtensionData,
    ) -> u64 {
        0
    }

    /// Captures executors and the revision describing those exact executors.
    ///
    /// The default is for turn-frozen contributors. Contributors with live surface
    /// changes must override this and derive both fields from one owner snapshot.
    fn surface_snapshot(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> ToolSurfaceSnapshot {
        ToolSurfaceSnapshot {
            tools: self.tools(session_store, thread_store),
            revision: self.surface_revision(session_store, thread_store),
        }
    }

    /// Returns the native tools visible for the supplied extension stores.
    fn tools(
        &self,
        session_store: &ExtensionData,
        thread_store: &ExtensionData,
    ) -> Vec<Arc<dyn ToolExecutor<ToolCall>>>;
}
