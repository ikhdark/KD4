use super::*;

impl ThreadManager {
    /// List `thread_id` plus all known descendants in its spawn subtree.
    pub async fn list_agent_subtree_thread_ids(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        // Read-only callers can traverse known edges while global certification
        // is withdrawn. Destructive callers enforce coverage at removal admission.
        self.state
            .reconciled_agent_subtree(thread_id, None)
            .await
    }

    /// Select the newest known descendants without collecting or sorting the
    /// whole subtree. The returned count includes the root and omitted members.
    pub async fn newest_agent_subtree_thread_ids(
        &self,
        root: ThreadId,
        max_descendants: usize,
    ) -> CodexResult<(Vec<ThreadId>, usize)> {
        let children = self
            .state
            .agent_subtree_children(root, None, true)
            .await?;
        let mut newest = std::collections::BTreeMap::new();
        let mut count = 1;
        for id in ThreadManagerState::agent_subtree_levels(root, children)
            .skip(1)
            .flatten()
        {
            count += 1;
            // Canonical UUID string order tracks creation time for UUIDv7.
            newest.insert(id.to_string(), id);
            if newest.len() > max_descendants {
                newest.pop_first();
            }
        }
        let selected = std::iter::once(root).chain(newest.into_values()).collect();
        Ok((selected, count))
    }
}

impl ThreadManagerState {
    /// List parent-child edges for currently loaded thread-spawn agents.
    pub(crate) async fn reconciled_agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
    ) -> CodexResult<Vec<ThreadId>> {
        self.agent_subtree(root, extra_registry, true).await
    }

    /// Best-effort membership for shutdown when durable reads fail. Callers must
    /// retain/report that failure rather than certify a complete subtree.
    pub(crate) async fn retained_agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
    ) -> CodexResult<Vec<ThreadId>> {
        self.agent_subtree(root, extra_registry, false).await
    }

    async fn agent_subtree(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<Vec<ThreadId>> {
        Ok(self
            .ordered_agent_subtree_levels(root, extra_registry, use_durable_graph)
            .await?
            .into_iter()
            .flatten()
            .collect())
    }

    pub(super) async fn ordered_agent_subtree_levels(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<Vec<Vec<ThreadId>>> {
        let children = self.agent_subtree_children(root, extra_registry, use_durable_graph).await?;
        Ok(Self::agent_subtree_levels(root, children)
            .map(|mut level| {
                level.sort_by_key(ToString::to_string);
                level
            })
            .collect())
    }

    async fn loaded_spawn_graph(&self) -> Arc<LoadedSpawnGraph> {
        use std::sync::atomic::Ordering;
        let revision = self.spawn_graph_revision.load(Ordering::Acquire);
        if let Some(snapshot) = self.loaded_spawn_graph.lock().unwrap_or_else(PoisonError::into_inner)
            .as_ref().filter(|snapshot| snapshot.revision == revision).cloned()
        {
            return snapshot;
        }
        let threads = self.threads.read().await;
        let revision = self.spawn_graph_revision.load(Ordering::Acquire);
        let mut cache = self.loaded_spawn_graph.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(snapshot) = cache.as_ref().filter(|snapshot| snapshot.revision == revision) {
            return Arc::clone(snapshot);
        }
        let mut registries = HashMap::new();
        let mut parents = HashMap::new();
        for thread in threads.values() {
            let registry = thread.codex.session.services.agent_control.registry();
            registries.entry(Arc::as_ptr(registry) as usize).or_insert_with(|| {
                parents.extend(registry.known_spawn_edges().into_iter().map(|(parent, child)| (child, parent)));
                Arc::downgrade(registry)
            });
        }
        for (child, thread) in threads.iter() {
            if let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { parent_thread_id, .. }) =
                    &thread.session_source
            {
                // Loaded source takes precedence over retained registry entries.
                parents.insert(*child, *parent_thread_id);
            }
        }
        let mut children = HashMap::<ThreadId, Vec<ThreadId>>::new();
        for (&child, &parent) in &parents {
            children.entry(parent).or_default().push(child);
        }
        let snapshot = Arc::new(LoadedSpawnGraph { revision, registries, parents, children });
        // A registry can mutate independently of the loaded thread map.
        if self.spawn_graph_revision.load(Ordering::Acquire) == revision {
            *cache = Some(Arc::clone(&snapshot));
        }
        snapshot
    }

    async fn agent_subtree_children(
        &self,
        root: ThreadId,
        extra_registry: Option<&Arc<AgentRegistry>>,
        use_durable_graph: bool,
    ) -> CodexResult<HashMap<ThreadId, Vec<ThreadId>>> {
        let graph = self.loaded_spawn_graph().await;
        // Known children shadow extra edges even if their current parent has
        // moved outside this subtree.
        let extra = extra_registry
            .filter(|registry| {
                // Most callers are themselves loaded. Their registry already
                // contributed to the snapshot; do not copy its whole edge map.
                !graph.registries.get(&(Arc::as_ptr(registry) as usize))
                    .is_some_and(|known| known.as_ptr() == Arc::as_ptr(registry))
            })
            .map(|registry| registry.known_spawn_edges())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, child)| !graph.parents.contains_key(child))
            .map(|(parent, child)| (child, parent))
            .collect::<HashMap<_, _>>();
        let mut extra_children = HashMap::<_, Vec<_>>::new();
        for (child, parent) in extra {
            extra_children.entry(parent).or_default().push(child);
        }
        let mut children = HashMap::<ThreadId, Vec<ThreadId>>::new();
        if use_durable_graph {
            let store = self.agent_graph_store().ok_or_else(|| {
                CodexErr::Fatal("durable agent graph backend unavailable".into())
            })?;
            let edges = store.list_indexed_reconciled_thread_spawn_edges(
                root, &graph.children, &extra_children,
            )
                .await
                .map_err(|err| CodexErr::Fatal(format!(
                    "failed to reconcile thread-spawn descendants: {err}"
                )))?;
            for (parent, child) in edges {
                children.entry(parent).or_default().push(child);
            }
            return Ok(children);
        }
        let mut visited = HashSet::from([root]);
        let mut pending = vec![root];
        while let Some(parent) = pending.pop() {
            for &child in graph.children.get(&parent).into_iter().flatten()
                .chain(extra_children.get(&parent).into_iter().flatten())
            {
                if visited.insert(child) {
                    children.entry(parent).or_default().push(child);
                    pending.push(child);
                }
            }
        }
        Ok(children)
    }

    fn agent_subtree_levels(
        root: ThreadId,
        mut children: HashMap<ThreadId, Vec<ThreadId>>,
    ) -> impl Iterator<Item = Vec<ThreadId>> {
        let mut seen = HashSet::from([root]);
        let mut level = vec![root];
        std::iter::from_fn(move || {
            if level.is_empty() {
                return None;
            }
            let current = std::mem::take(&mut level);
            for parent in &current {
                for child in children.remove(parent).unwrap_or_default() {
                    if seen.insert(child) {
                        level.push(child);
                    }
                }
            }
            Some(current)
        })
    }

    /// List parent-child edges for currently loaded thread-spawn agents.
    pub(crate) async fn list_live_thread_spawn_edges(&self) -> Vec<(ThreadId, ThreadId)> {
        self.threads
            .read()
            .await
            .iter()
            .filter_map(|(thread_id, thread)| {
                match &thread.session_source {
                    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                        parent_thread_id,
                        ..
                    }) => Some((*parent_thread_id, *thread_id)),
                    _ => None,
                }
            })
            .collect()
    }
}
