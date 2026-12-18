use super::*;
use tokio_util::task::AbortOnDropHandle;

impl AgentControl {
    pub(crate) async fn list_live_agent_subtree_thread_ids(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        let mut thread_ids = vec![agent_id];
        thread_ids.extend(self.live_thread_spawn_descendants(agent_id).await?);
        Ok(thread_ids)
    }

    pub(crate) async fn list_turn_owned_agent_subtree(
        &self,
        parent: ThreadId,
        turn_id: &str,
    ) -> CodexResult<HashMap<ThreadId, ThreadId>> {
        let state = self.upgrade()?;
        let graph = Self::require_agent_graph(&state)?;
        // Registry snapshots take a synchronous mutex. Keep them off the Stop
        // caller's async poll so this read cannot pin its deadline or exact delivery.
        static SNAPSHOT_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
        let permit = SNAPSHOT_SLOTS.acquire().await.map_err(|_| {
            CodexErr::Fatal("turn-owned agent discovery snapshot admission closed".into())
        })?;
        let registry = Arc::clone(&self.state);
        // Drop can abort a queued snapshot. An already-running read can finish,
        // but keeps its slot until then and cannot enqueue any interrupt.
        let snapshot = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (registry.followup_started_children(), registry.known_spawn_edges())
        }));
        let (reused_roots, known_edges) = snapshot.await.map_err(|error| {
            CodexErr::Fatal(format!("failed to read turn-owned agent discovery snapshot: {error}"))
        })?;
        let mut parents = known_edges.into_iter()
            .map(|(parent, child)| (child, parent)).collect::<HashMap<_, _>>();
        parents.extend(state.list_live_thread_spawn_edges().await.into_iter()
            .map(|(parent, child)| (child, parent)));
        let live_edges = parents.into_iter().map(|(child, parent)| (parent, child)).collect();
        // Live edges can refine routing, but creation-turn authority comes only
        // from the durable open branch. A later follow-up can revoke that authority.
        let allowed = graph
            .list_turn_owned_thread_spawn_descendants(parent, turn_id, Default::default())
            .await
            .map_err(|error| CodexErr::Fatal(format!("failed to read turn-owned children: {error}")))?
            .into_iter()
            .collect::<HashSet<_>>();
        let edges = graph
            .list_reconciled_thread_spawn_edges(parent, live_edges)
            .await
            .map_err(|error| CodexErr::Fatal(format!("failed to reconcile turn-owned children: {error}")))?;
        let mut children = HashMap::<ThreadId, Vec<ThreadId>>::new();
        for (owner, child) in edges {
            if allowed.contains(&child) && (owner != parent || !reused_roots.contains(&child)) {
                children.entry(owner).or_default().push(child);
            }
        }
        let mut seen = HashSet::from([parent]);
        let mut pending = vec![(parent, parent)];
        let mut result = HashMap::new();
        while let Some((owner, root)) = pending.pop() {
            for child in children.remove(&owner).unwrap_or_default() {
                if seen.insert(child) {
                    let root = if owner == parent { child } else { root };
                    result.insert(child, root);
                    pending.push((child, root));
                }
            }
        }
        Ok(result)
    }

    pub(crate) async fn format_environment_context_subagents(
        &self,
        parent_thread_id: ThreadId,
    ) -> String {
        let Ok(agents) = self.open_thread_spawn_children(parent_thread_id).await else {
            return String::new();
        };

        agents
            .into_iter()
            .map(|(thread_id, metadata)| {
                let reference = metadata
                    .agent_path
                    .as_ref()
                    .map(|agent_path| agent_path.name().to_string())
                    .unwrap_or_else(|| thread_id.to_string());
                format_subagent_context_line(reference.as_str(), metadata.agent_nickname.as_deref())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) async fn list_agents_with_task_snapshots(
        &self,
        current_session_source: &SessionSource,
        path_prefix: Option<&str>,
    ) -> CodexResult<(Vec<ListedAgent>, HashMap<codex_agent_task_store::AssignmentId, codex_agent_task_store::AgentTask>)> {
        let state = self.upgrade()?;
        let mut task_snapshots = HashMap::new();
        let resolved_prefix = path_prefix
            .map(|prefix| {
                current_session_source
                    .get_agent_path()
                    .unwrap_or_else(AgentPath::root)
                    .resolve(prefix)
                    .map_err(CodexErr::UnsupportedOperation)
            })
            .transpose()?;

        let root_id = self
            .state
            .agent_id_for_path(&AgentPath::root())
            .unwrap_or_else(|| ThreadId::from(self.session_id));
        if let Err(error) = self
            .restore_cold_descendants_inner(root_id, true, resolved_prefix.as_ref())
            .await
        {
            tracing::warn!(target: "codex_core::agent::control", %error, "could not recover an unavailable descendant");
        }

        // Hydrate identities only. Known agents bypass both the binding
        // rehydration and its per-thread linear registry search.
        let known_ids = self
            .state
            .live_agents()
            .into_iter()
            .filter_map(|metadata| metadata.agent_id)
            .collect::<HashSet<_>>();
        let mut bindings = self.task_coordinator().bindings_for_recovery();
        bindings.sort_by(|left, right| left.agent_path.cmp(&right.agent_path));
        let mut candidates = Vec::new();
        for binding in bindings {
            let Some(raw_id) = binding.thread_id.as_deref() else {
                // An unstarted launch has no thread yet.
                continue;
            };
            let path = AgentPath::try_from(binding.agent_path.as_str())
                .map_err(CodexErr::InvalidRequest)?;
            if resolved_prefix
                .as_ref()
                .is_some_and(|prefix| !agent_matches_prefix(Some(&path), prefix))
            {
                continue;
            }
            let id = ThreadId::from_string(raw_id).map_err(|_| {
                CodexErr::InvalidRequest(format!("retained agent `{path}` has no valid thread id"))
            })?;
            if !known_ids.contains(&id) {
                candidates.push((id, path, binding));
            }
        }
        // Closed task bindings remain addressable through task lookup. A
        // retained edge outside the Open traversal is not a listing candidate.
        // Historical gaps can hide edges from both traversals; those bindings
        // still get their exact membership check.
        let closed_ids = if !candidates.is_empty() {
            let graph = Self::require_agent_graph(&state)?;
            let branch_root = resolved_prefix
                .as_ref()
                .and_then(|prefix| self.state.agent_id_for_path(prefix))
                .unwrap_or(root_id);
            let retained = graph
                .list_thread_spawn_descendants(branch_root, None)
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            let open = graph
                .list_thread_spawn_descendants(
                    branch_root,
                    Some(codex_agent_graph_store::ThreadSpawnEdgeStatus::Open),
                )
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?
                .into_iter()
                .collect::<HashSet<_>>();
            retained
                .into_iter()
                .filter(|id| !open.contains(id))
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        for (id, path, binding) in candidates {
            if closed_ids.contains(&id) {
                continue;
            }
            match self.rehydrate_binding(binding).await {
                Ok(()) => {}
                // Closed, superseded, archived, deleted or closing agents are not open
                // members. Omit them instead of failing the listing for every agent.
                Err(CodexErr::ThreadNotFound(_) | CodexErr::UnsupportedOperation(_)) => {}
                Err(error) => {
                    return Err(CodexErr::InvalidRequest(format!(
                        "retained agent `{path}` is unavailable: {error}"
                    )));
                }
            }
        }
        let mut live_agents = self.state.live_agents();
        live_agents.sort_by(|left, right| {
            left.agent_path
                .as_deref()
                .unwrap_or_default()
                .cmp(right.agent_path.as_deref().unwrap_or_default())
                .then_with(|| {
                    left.agent_id
                        .map(|id| id.to_string())
                        .unwrap_or_default()
                        .cmp(&right.agent_id.map(|id| id.to_string()).unwrap_or_default())
                })
        });

        let root_path = AgentPath::root();
        let mut agents = Vec::with_capacity(live_agents.len().saturating_add(1));
        if resolved_prefix
            .as_ref()
            .is_none_or(|prefix| agent_matches_prefix(Some(&root_path), prefix))
            && let Some(root_thread_id) = self.state.agent_id_for_path(&root_path)
            && let Ok(root_thread) = state.get_thread(root_thread_id).await
        {
            agents.push(ListedAgent {
                agent_name: root_path.to_string(),
                agent_status: root_thread.listed_agent_status(),
                cold_report_revision: None,
                runtime_loaded: true,
                last_task_message: Some(ROOT_LAST_TASK_MESSAGE.to_string()),
            });
        }

        for metadata in live_agents {
            let Some(thread_id) = metadata.agent_id else {
                continue;
            };
            if resolved_prefix
                .as_ref()
                .is_some_and(|prefix| !agent_matches_prefix(metadata.agent_path.as_ref(), prefix))
            {
                continue;
            }

            let runtime = state.get_thread(thread_id).await.ok();
            let runtime_loaded = runtime.is_some();
            let (status, cold_report_revision) = if let Some(thread) = runtime {
                (thread.listed_agent_status(), None)
            } else if let Some(path) = metadata.agent_path.as_ref()
                && let Some(task) = self.cold_agent_task(path, thread_id).await
            {
                let status = cold_agent_status_from_task(&task).unwrap_or(AgentStatus::NotFound);
                let revision = super::super::status::cold_agent_report_revision(&task);
                task_snapshots.insert(task.assignment.assignment_id, task);
                (Arc::new(status), revision)
            } else {
                (Arc::new(AgentStatus::NotFound), None)
            };
            let agent_name = metadata
                .agent_path
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| thread_id.to_string());
            let last_task_message = metadata.last_task_message.clone();
            agents.push(ListedAgent {
                agent_name,
                agent_status: status,
                cold_report_revision,
                runtime_loaded,
                last_task_message,
            });
        }

        Ok((agents, task_snapshots))
    }
}
