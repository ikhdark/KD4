use super::*;
use crate::agent::AgentTreeClosingGuard;

/// Owned admission fence. Dropping before the durable commit restores admission;
/// after commit, UUIDs stay retired for this manager's lifetime.
pub struct ThreadRemovalGuard {
    state: Arc<ThreadManagerState>,
    ids: HashSet<ThreadId>,
    closing: HashMap<usize, AgentTreeClosingGuard>,
}

impl ThreadRemovalGuard {
    pub fn commit(&mut self, deleted_ids: &[ThreadId]) {
        // A reparent may have removed an earlier discovered member before the
        // final plan. Retire only the exact committed deletion receipt.
        let mut removing = self.state.removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        removing.extend(deleted_ids.iter().map(|id| (*id, ThreadRemovalPhase::Committed)));
    }

    pub fn commit_thread(&mut self, id: ThreadId) {
        self.commit(&[id]);
    }

    async fn mark(&mut self, ids: &[ThreadId]) -> CodexResult<()> {
        // Publication uses the same lock order: thread map, then removal set.
        // Neither lock spans persistence or runtime shutdown.
        let threads = self.state.threads.read().await;
        let mut removing = self
            .state
            .removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ids
            .iter()
            .any(|id| removing.contains_key(id) && !self.ids.contains(id))
        {
            return Err(CodexErr::InvalidRequest(
                "overlapping subtree removal".into(),
            ));
        }
        for &id in ids {
            removing.entry(id).or_insert(ThreadRemovalPhase::Preparing);
        }
        self.ids.extend(ids.iter().copied());
        drop(removing);
        for thread in threads.values() {
            let registry = thread.codex.session.services.agent_control.registry();
            self.closing
                .entry(Arc::as_ptr(registry) as usize)
                .or_insert_with(|| registry.begin_closing_agent_tree(ids[0]));
        }
        for closing in self.closing.values_mut() {
            closing.mark_threads(self.ids.iter().copied());
        }
        Ok(())
    }
}

impl Drop for ThreadRemovalGuard {
    fn drop(&mut self) {
        let mut removing = self
            .state
            .removing_threads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in &self.ids {
            if removing.get(id) == Some(&ThreadRemovalPhase::Preparing) {
                removing.remove(id);
            }
        }
        // Registry closing guards retain pending failed admissions until cleanup drains.
    }
}

fn incomplete_edge_coverage() -> CodexErr {
    CodexErr::InvalidRequest(
        "thread index is incomplete; archive or delete requires complete descendant coverage"
            .to_string(),
    )
}

impl ThreadManager {
    /// Wait before taking exclusive mutation admission. This phase does not
    /// inspect, fence or mutate a particular subtree.
    pub async fn await_agent_subtree_removal_coverage(&self) -> CodexResult<()> {
        // Read-only restoration can use known edges, but destructive operations
        // must not orphan descendants missing from an incomplete index.
        let store = self.state.agent_graph_store().ok_or_else(|| {
            CodexErr::InvalidRequest(
                "descendant coverage is unavailable; archive or delete requires a durable index"
                    .to_string(),
            )
        })?;
        if !store
            .await_edge_coverage()
            .await
            .map_err(|err| CodexErr::Fatal(err.to_string()))?
        {
            return Err(incomplete_edge_coverage());
        }
        Ok(())
    }

    /// Fence the actual session registries before selecting the final mixed subtree.
    /// A late publication is either discovered before its parent is fenced, or rejected.
    pub async fn begin_agent_subtree_removal(
        &self,
        root: ThreadId,
    ) -> CodexResult<(ThreadRemovalGuard, Vec<ThreadId>)> {
        self.await_agent_subtree_removal_coverage().await?;
        self.begin_agent_subtree_removal_if_covered(root).await
    }

    /// Recheck the coverage proof under admission without waiting for backfill.
    pub async fn begin_agent_subtree_removal_if_covered(
        &self,
        root: ThreadId,
    ) -> CodexResult<(ThreadRemovalGuard, Vec<ThreadId>)> {
        let (guard, levels) = self
            .begin_agent_subtree_removal_levels_if_covered(root)
            .await?;
        Ok((guard, levels.into_iter().flatten().collect()))
    }

    /// Return the exact fenced tree in ordered depths, so delete can quiesce
    /// peers concurrently without requesting a parent's shutdown early.
    pub async fn begin_agent_subtree_removal_levels_if_covered(
        &self,
        root: ThreadId,
    ) -> CodexResult<(ThreadRemovalGuard, Vec<Vec<ThreadId>>)> {
        let store = self.state.agent_graph_store().ok_or_else(|| {
            CodexErr::InvalidRequest(
                "descendant coverage is unavailable; archive or delete requires a durable index"
                    .to_string(),
            )
        })?;
        if !store
            .edge_coverage_certified()
            .await
            .map_err(|err| CodexErr::Fatal(err.to_string()))?
        {
            return Err(incomplete_edge_coverage());
        }
        let mut guard = ThreadRemovalGuard {
            state: Arc::clone(&self.state),
            ids: HashSet::new(),
            closing: HashMap::new(),
        };
        guard.mark(&[root]).await?;
        loop {
            let levels = self.state
                .ordered_agent_subtree_levels(root, None, true)
                .await?;
            let new_ids = levels
                .iter()
                .flatten()
                .filter(|id| !guard.ids.contains(id))
                .copied()
                .collect::<Vec<_>>();
            if new_ids.is_empty() {
                return Ok((guard, levels));
            }
            guard.mark(&new_ids).await?;
        }
    }
}
