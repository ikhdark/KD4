use std::future::Future;
use std::pin::Pin;

use codex_protocol::ThreadId;
use serde::Deserialize;
use serde::Serialize;

use crate::AgentGraphStoreResult;

/// Lifecycle status attached to a directional thread-spawn edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadSpawnEdgeStatus {
    /// The child thread is still live or resumable as an open spawned agent.
    Open,
    /// The child thread has been closed from the parent/child graph's perspective.
    Closed,
}

/// Future returned by [`AgentGraphStore`] operations.
pub type AgentGraphStoreFuture<'a, T> =
    Pin<Box<dyn Future<Output = AgentGraphStoreResult<T>> + Send + 'a>>;

/// Storage-neutral boundary for persisted thread-spawn parent/child topology.
///
/// Implementations are expected to return stable ordering for list methods so callers can merge
/// persisted graph state with live in-memory state without introducing nondeterministic output.
pub trait AgentGraphStore: Send + Sync {
    /// Waits, within the owner's bound, for durable edges to cover rollouts written earlier, and
    /// returns whether they do. Call it before reading an absent edge as "no such descendant".
    fn await_edge_coverage(&self) -> AgentGraphStoreFuture<'_, bool>;

    /// Whether durable edges cover earlier rollouts right now, without waiting.
    fn edge_coverage_certified(&self) -> AgentGraphStoreFuture<'_, bool>;

    /// Reconcile retained/live edges with current durable parent authority, then
    /// return reachable edges from the root. A durable incoming edge wins over
    /// a supplied edge for the same child, including Closed/future-status edges.
    /// Implementations must terminate on legacy cycles and avoid per-node I/O.
    fn list_reconciled_thread_spawn_edges(
        &self,
        root_thread_id: ThreadId,
        live_edges: Vec<(ThreadId, ThreadId)>,
    ) -> AgentGraphStoreFuture<'_, Vec<(ThreadId, ThreadId)>>;

    /// Reconcile using a parent-indexed overlay. The two maps jointly contain
    /// at most one incoming overlay edge per child. Stores without indexed
    /// traversal can use the same full-overlay path as existing callers.
    fn list_indexed_reconciled_thread_spawn_edges<'a>(
        &'a self,
        root: ThreadId,
        retained: &'a std::collections::HashMap<ThreadId, Vec<ThreadId>>,
        extra: &'a std::collections::HashMap<ThreadId, Vec<ThreadId>>,
    ) -> AgentGraphStoreFuture<'a, Vec<(ThreadId, ThreadId)>> {
        let edges = retained.iter().chain(extra)
            .flat_map(|(&parent, children)| children.iter().map(move |&child| (parent, child)))
            .collect();
        self.list_reconciled_thread_spawn_edges(root, edges)
    }

    /// Insert or replace the directional parent/child edge for a spawned thread.
    ///
    /// `child_thread_id` has at most one persisted parent, and persisted edges must remain
    /// acyclic. Re-inserting the same child should update both the parent and status to match the
    /// supplied values, unless the requested reparenting would create a cycle.
    ///
    /// Topology validation and replacement must preserve these invariants under concurrent writes.
    /// Rejected topology changes return `AgentGraphStoreError::InvalidRequest` and leave existing
    /// relationships, including their statuses, unchanged.
    fn upsert_thread_spawn_edge(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
        status: ThreadSpawnEdgeStatus,
    ) -> AgentGraphStoreFuture<'_, ()>;

    /// Record immutable creation-turn ownership for the current parent.
    fn set_thread_spawn_turn_owner<'a>(
        &'a self,
        parent: ThreadId,
        child: ThreadId,
        turn_id: &'a str,
    ) -> AgentGraphStoreFuture<'a, bool>;

    /// List the identified turn's admitted child subtrees, traversing only open edges.
    /// Accepted live follow-up ownership supersedes creation ownership only
    /// while its parent still matches the current durable incoming edge.
    fn list_turn_owned_thread_spawn_descendants<'a>(
        &'a self,
        parent: ThreadId,
        turn_id: &'a str,
        live_turn_owners: std::collections::HashMap<ThreadId, (ThreadId, String)>,
    ) -> AgentGraphStoreFuture<'a, Vec<ThreadId>>;

    /// Retain a versioned instruction snapshot before admitting the child's first work.
    fn retain_thread_spawn_instruction_snapshot<'a>(
        &'a self,
        parent: ThreadId,
        child: ThreadId,
        snapshot: &'a str,
    ) -> AgentGraphStoreFuture<'a, bool>;

    fn thread_spawn_instruction_snapshot(&self, child: ThreadId)
        -> AgentGraphStoreFuture<'_, Option<String>>;

    /// Update the persisted lifecycle status of a spawned thread's incoming edge.
    ///
    /// Implementations should treat missing children as a successful no-op.
    fn set_thread_spawn_edge_status(
        &self,
        child_thread_id: ThreadId,
        status: ThreadSpawnEdgeStatus,
    ) -> AgentGraphStoreFuture<'_, ()>;

    /// List direct spawned children of a parent thread.
    ///
    /// When `status_filter` is `Some`, only child edges with that exact status are returned. When
    /// it is `None`, all direct child edges are returned regardless of status, including statuses
    /// that may be added by a future store implementation.
    fn list_thread_spawn_children(
        &self,
        parent_thread_id: ThreadId,
        status_filter: Option<ThreadSpawnEdgeStatus>,
    ) -> AgentGraphStoreFuture<'_, Vec<ThreadId>>;

    /// Check one current incoming edge without requiring a sibling inventory.
    fn has_thread_spawn_child(
        &self,
        parent_thread_id: ThreadId,
        child_thread_id: ThreadId,
        status: ThreadSpawnEdgeStatus,
    ) -> AgentGraphStoreFuture<'_, bool>;

    /// List spawned descendants breadth-first by depth, then by thread id.
    ///
    /// `status_filter` is applied to every traversed edge, not just to the returned descendants.
    /// For example, `Some(Open)` walks only open edges, so descendants under a closed edge are not
    /// included even if their own incoming edge is open. `None` walks and returns every persisted
    /// edge regardless of status.
    fn list_thread_spawn_descendants(
        &self,
        root_thread_id: ThreadId,
        status_filter: Option<ThreadSpawnEdgeStatus>,
    ) -> AgentGraphStoreFuture<'_, Vec<ThreadId>>;
}
